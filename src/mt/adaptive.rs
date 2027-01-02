//! Decoding a stream that is still arriving.
//!
//! [`super`] decodes a stream the way 7-Zip does: hand it a reader, get bytes
//! out, and every thread the plan asked for runs for the whole call. That is
//! the fastest way to decode an archive that is already on disk, and it is
//! what the throughput numbers in `docs/perf-log.md` are measured against.
//!
//! It is the wrong shape for a caller decoding an archive while it downloads.
//! Such a caller wants to stay single-threaded while it is chasing the tail of
//! the byte flow — decode what has arrived, cheaply, with one decoder and no
//! blocks in flight — and to spread across threads only once a backlog of
//! fully-arrived runs has built up, and then to go back. It cannot block on a
//! reader, because there is nothing to read yet; it decides what to do next
//! from what it can see, so it needs to see the backlog.
//!
//! [`Lzma2AdaptiveDecoder`] is that shape: bytes go in with
//! [`feed`](Lzma2AdaptiveDecoder::feed), which never blocks, output comes out
//! of [`drain`](Lzma2AdaptiveDecoder::drain) as (offset, bytes) blocks, and
//! [`set_threads`](Lzma2AdaptiveDecoder::set_threads) changes the mode at the
//! next run boundary without re-decoding or re-buffering anything. Both modes
//! decode the identical runs found by the identical [`Lzma2RunScanner`], so
//! switching between them cannot change the output.
//!
//! A stream that is already all there can be given to
//! [`set_source`](Lzma2AdaptiveDecoder::set_source) instead of being fed.
//! The runs are then read by whoever decodes them, a piece at a time, and
//! their input is never held whole.
//!
//! C: nothing. See [`super::pool`] for why the `MtDec` ring could not be bent
//! into this shape, and `docs/porting.md` for the record of the deviation.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;
use core::ops::Range;
use std::sync::Arc;

use crate::buffer::DicBuf;
use crate::error::{Error, FinishMode, Status};
use crate::lzma2::Lzma2Decoder;

use crate::lzma2::scan::{Lzma2Run, Lzma2RunScanner, MAX_RUNS_AHEAD, reserve_run};
use crate::mt::Lzma2MtOptions;
use crate::mt::at::ReadAt;
#[cfg(feature = "crc")]
use crate::mt::checksum::{BlockChecks, ChecksumPlan, Segmenter};
use crate::mt::pool::{Done, Job, Pool, locate};
use crate::mt::segq::{PIECE_OVERHEAD, SegQueue};
use crate::mt::source::RunSource;

/// How much of the single-threaded decoder's dictionary is filled before it is
/// handed to the caller. C: `props.outStep_ST`.
const OUT_STEP_ST: usize = 1 << 20;

/// The least the input buffer may claim of the memory limit, whatever share
/// of it the rest of the decode has taken. Small enough to be no burden under
/// the smallest limits anyone sets, large enough that a decoder is never fed a
/// stream a page at a time.
const MIN_BUF_BUDGET: u64 = 1 << 20;

/// The least a caller's piece is counted as when the bound and the input
/// budget are reckoned in pieces: the stream's own piece size governs, and
/// this only keeps a stream fed in tiny pieces from being bound to a few of
/// them.
const MIN_PIECE: u64 = 64 << 10;

/// The size a copied input piece is cut to when the budget allows more.
///
/// Small enough that the pieces of a stream are all the same size and so
/// recycle through the queue's pool, large enough that a run of any ordinary
/// size still spans only a handful of them.
const PIECE_TARGET: usize = 4 << 20;

/// Why [`Lzma2AdaptiveDecoder::drain`] stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainStatus {
    /// Everything that could be decoded from the bytes fed so far has been.
    /// Feed more.
    NeedsMoreInput,
    /// Output was produced and there may be more immediately available; the
    /// caller got control back so that it can reconsider the thread count.
    /// With [`Lzma2AdaptiveDecoder::set_hand_back_waits`] on, it also means
    /// a worker is decoding and nothing else could be done without waiting.
    Progress,
    /// The stream's end marker was reached and every block has been delivered.
    Finished,
}

/// Where the decoder's memory is, and why it last held work back: what a
/// caller tuning its read-ahead, or a harness explaining a decode, reads to
/// see the mechanism rather than guess at it.
///
/// Every byte figure is capacity, as in
/// [`held_bytes`](Lzma2AdaptiveDecoder::held_bytes). The first three split
/// that figure and add up to it, the fourth is
/// [`parked_bytes`](Lzma2AdaptiveDecoder::parked_bytes), and all four
/// together are everything the memory limit governs. A snapshot: it is taken
/// by [`ledger`](Lzma2AdaptiveDecoder::ledger) and does not move afterwards.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct AdaptiveLedger {
    /// Input pieces held: unclaimed, and claimed but still read by a worker.
    pub input_bytes: u64,
    /// The buffers of the runs out with workers.
    pub runs_out_bytes: u64,
    /// The decoded blocks waiting to be handed over.
    pub runs_waiting_bytes: u64,
    /// Output buffers and input pieces parked for reuse, which the decoder
    /// gives back rather than refuse work or exceed its limit.
    pub parked_bytes: u64,
    /// The most the decoder has held, parked capacity included: the peak of
    /// [`held_bytes`](Lzma2AdaptiveDecoder::held_bytes) plus
    /// [`parked_bytes`](Lzma2AdaptiveDecoder::parked_bytes), which is what
    /// the memory limit governs.
    pub peak_held_bytes: u64,
    /// Runs handed to a worker and not yet taken back: being decoded, or
    /// decoded and not yet collected.
    pub runs_out: usize,
    /// Runs a worker is decoding right now: [`Self::runs_out`] less the ones
    /// no worker has taken yet and the ones whose blocks are finished and
    /// waiting to be collected.
    pub runs_decoding: usize,
    /// Decoded blocks waiting their turn to be handed over.
    pub runs_waiting: usize,
    /// Runs held back at least once because every worker had one.
    pub refused_busy: u64,
    /// Runs held back at least once because there was no room for their
    /// buffer under the limit, while other runs were out.
    pub refused_room: u64,
    /// Runs decoded on the calling thread because there was no room for
    /// them and nothing out whose landing could make some.
    pub refused_room_chase: u64,
    /// Runs decoded on the calling thread because they were too large for
    /// the limit at all.
    pub refused_too_large: u64,
    /// Times there was no complete run at the cursor to dispatch.
    pub refused_incomplete: u64,
    /// Times a piece of input was refused, in whole or in part.
    pub input_refusals: u64,
    /// Times parked capacity was given back to let a run through.
    pub sheds: u64,
}

/// Why a run was held back, for counting each run once per cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    Busy,
    Room,
    RoomChase,
    TooLarge,
}

/// A block of decoded output, in the order the caller asked for.
type Ready = (u64, DicBuf, usize);

/// A block a limited drain handed out only part of: its offset, its buffer,
/// how much of the buffer is output, and how much of that has been delivered.
type Part = (u64, DicBuf, usize, usize);

/// What came of trying to hand the run at the cursor to a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dispatch {
    /// A worker has it.
    Sent,
    /// There is a run to dispatch but no room to dispatch it: every worker is
    /// busy, or the memory limit is reached with blocks still in flight. Wait
    /// for one rather than decoding it on the caller's thread.
    Busy,
    /// Nothing to dispatch *yet*: there is no complete run at the cursor. More
    /// input may change that, so a caller that would rather wait than
    /// serialise can wait here.
    None,
    /// Nothing to dispatch, and no amount of waiting will change it: one
    /// thread, a run the chase has already started, a run too large for the
    /// memory limit, or no thread could be spawned. The chase decoder has to
    /// take this one or nothing will ever move.
    Chase,
}

/// Records one diagnostic counter, and nothing at all unless the counters are
/// built. Every use of `Stats` goes through it, so a default build carries
/// neither the arithmetic nor the fields it would write to.
macro_rules! stat {
    ($($t:tt)*) => {
        #[cfg(feature = "adaptive-stats")]
        {
            $($t)*
        }
    };
}

/// Diagnostic counters, so that a regression can be attributed to a mechanism
/// rather than guessed at. Behind `adaptive-stats`, which is not a default
/// feature: they are for a decoder under a profiler, not for the decoder a
/// program ships. With the feature on they are printed when the decoder is
/// dropped and `LZMA_ADAPTIVE_STATS` is set in the environment.
#[cfg(feature = "adaptive-stats")]
#[derive(Default, Debug)]
struct Stats {
    sent: u64,
    busy: u64,
    none: u64,
    chase_threads1: u64,
    chase_st_in_run: u64,
    chase_too_big: u64,
    chase_no_room: u64,
    chase_pool_empty: u64,
    chase_steps_none_arm: u64,
    chase_steps: u64,
    worker_bytes: u64,
    parked_out: u64,
    dropped_out: u64,
    surplus_out: u64,
    out_allocations: u64,
    out_allocated_bytes: u64,
    shed_output_buffers: u64,
    shed_output_bytes: u64,
    shed_input_bytes: u64,
    peak_held: u64,
    peak_buf_cap: u64,
    peak_out_flight: u64,
    peak_ready: u64,
    peak_spare: u64,
    refused_held: u64,
    shed: u64,
    max_outstanding: u64,
    in_reused: u64,
    in_fresh: u64,
    in_grown: u64,
    in_reclaimed: u64,
}

/// An LZMA2 decoder that is fed input and switches between single- and
/// multi-threaded decoding while it runs.
pub struct Lzma2AdaptiveDecoder {
    #[cfg(feature = "adaptive-stats")]
    stats: Stats,
    dict_prop: u8,
    memory_limit: u64,
    /// Whether the chase decoder's dictionary counts against the limit, and
    /// what it counts for: nothing until it is allocated. See
    /// [`Lzma2AdaptiveDecoder::set_dictionary_charged`].
    charge_dic: bool,
    dic_charge: u64,
    threads: usize,
    /// The threads the caller reads ahead for. See
    /// [`Lzma2AdaptiveDecoder::set_read_ahead`].
    read_ahead: usize,
    /// Whether a drain hands control back instead of waiting for a worker.
    /// See [`Lzma2AdaptiveDecoder::set_hand_back_waits`].
    hand_back_waits: bool,
    ordered: bool,
    chase: bool,
    /// Whether the last input offered was refused outright and nothing has
    /// freed room since. A decoder that has refused input is not waiting for
    /// it.
    input_refused: bool,

    // Input, as the pieces it was handed over in. Nothing before `cursor_in`
    // is retained, and a piece a worker still holds is freed when the worker
    // lets go rather than when the cursor passes it.
    segs: SegQueue,
    input_done: bool,
    /// Where the input is read from, when it is not fed. Everything above
    /// stays empty then. `AssertUnwindSafe` keeps the decoder's auto traits
    /// as they are without a source: a read that panicked leaves buffers
    /// whose contents are not looked at again.
    from: core::panic::AssertUnwindSafe<Option<RunSource>>,

    // Run discovery.
    scanner: Lzma2RunScanner,
    pending: VecDeque<Lzma2Run>,
    /// Offset of the stream's end marker, once it has been found.
    stream_end: Option<u64>,

    // The one cursor both modes claim work at. Everything before it has been
    // claimed by exactly one of them, in stream order.
    cursor_in: u64,
    cursor_out: u64,
    next_index: u64,
    runs_claimed: u64,

    // The single-threaded chase decoder, built on first use.
    st: Option<Lzma2Decoder>,
    st_wr: usize,
    /// True while the single-threaded decoder is part way through a run. The
    /// threaded path must not claim a run it has started.
    st_in_run: bool,
    /// The proven lone run uses the worker path's located corruption error.
    st_lone_run: bool,
    /// Where the last run the chase finished ends: the start of the next run,
    /// which the chase is not in when it stops there.
    st_retired_end: u64,

    // The worker pool, spawned on first dispatch.
    pool: Option<Pool>,
    outstanding: usize,
    /// What the runs out with workers are charged for: each one's output
    /// buffer, as it was when it left. The job carries the figure and hands it
    /// back, so what comes off is exactly what went on.
    outstanding_bytes: u64,

    // Decoded blocks waiting for their turn.
    ready: BTreeMap<u64, Ready>,
    /// The block `drain_upto` stopped in the middle of. Delivered before
    /// anything else, so a limited drain cuts a block without reordering it.
    part: Option<Part>,
    /// The capacity of every decoded block held here, in `ready` and in
    /// `part`. Capacity, not length: a block half handed over still owns the
    /// whole buffer until the rest of it goes.
    ready_cap: u64,
    emitted_out: u64,
    spare_out: Vec<Vec<u8>>,
    /// The capacity parked in the two pools above.
    spare_cap: u64,
    /// Where a run's output over the backing's in-RAM limit, and the chase
    /// decoder's dictionary over it, are lent from. `None` keeps all of it
    /// in RAM.
    window: Option<crate::WindowBacking>,
    /// Windows whose runs have been handed over, kept for the next runs over
    /// the in-RAM limit. They hold no RAM, so nothing above counts them;
    /// with the runs out and landed they are kept to one per thread.
    spare_lent: Vec<DicBuf>,
    /// The longest run a worker decodes into a lent window:
    /// [`Lzma2Decoder::max_worker_window_len`]. A longer one goes to the
    /// chase decoder.
    lent_max: usize,
    /// The unpacked length of the runs out with workers whose output is lent:
    /// part of `outstanding_unpacked` that holds no RAM.
    outstanding_lent: u64,
    /// The part of `ready_bytes` whose buffers are lent.
    ready_lent: u64,
    /// The allocator's own error for the earliest failed run, beside
    /// `failed`; moved to `window_err` when that failure is reported.
    /// `AssertUnwindSafe` keeps the decoder's auto traits as they are with
    /// no backing: it is only held and handed back.
    failed_window: core::panic::AssertUnwindSafe<Option<crate::WindowAllocError>>,
    /// The allocator's own error behind the [`Error::WindowAlloc`] the
    /// decoder last failed with, for
    /// [`Lzma2AdaptiveDecoder::take_window_error`].
    window_err: core::panic::AssertUnwindSafe<Option<crate::WindowAllocError>>,
    /// The source's own error for the earliest failed run, as
    /// `failed_window` is the allocator's.
    failed_read: core::panic::AssertUnwindSafe<Option<std::io::Error>>,
    /// The source's own error behind the [`Error::Read`] the decoder last
    /// failed with, for [`Lzma2AdaptiveDecoder::take_read_error`].
    read_err: core::panic::AssertUnwindSafe<Option<std::io::Error>>,
    /// The unpacked length of the runs out with workers. Charged and refunded
    /// from the figure the job carries, so it cannot drift from the buffers it
    /// stands for.
    outstanding_unpacked: u64,
    /// The packed length of the runs out with workers: their input, which the
    /// queue goes on charging for until each one lands.
    outstanding_packed: u64,
    /// Output decoded but not yet handed over, by length: what a caller
    /// steering its read-ahead by [`Lzma2AdaptiveDecoder::in_flight_bytes`]
    /// is told about.
    ready_bytes: u64,
    /// What the chase decoder has produced on the calling thread.
    chase_bytes: u64,
    /// What the last run dispatched needed, unpacked and packed. What a parked
    /// buffer is worth keeping for, once the backlog is empty.
    last_unpacked: u64,
    /// Input allowed while no run size is known. Doubles on demand; see
    /// [`Lzma2AdaptiveDecoder::room_to_take`].
    scan_reserve: u64,
    last_packed: u64,

    // What each run's decoder checksummed, worker or chase alike. See
    // [`crate::checksum`]: this is computed where the bytes were produced,
    // never on the caller's thread as it drains.
    #[cfg(feature = "crc")]
    plan: ChecksumPlan,
    #[cfg(feature = "crc")]
    checks: Vec<BlockChecks>,
    /// The chase decoder's open segment run, carried across calls so a run it
    /// decodes in many steps yields the segments the split points ask for and
    /// not one per step.
    #[cfg(feature = "crc")]
    st_seg: Option<Segmenter>,

    /// The counters [`Lzma2AdaptiveDecoder::ledger`] reports.
    ledger: AdaptiveLedger,
    /// The run last held back and every cause it has been held back for, one
    /// bit per [`Refusal`], so a run refused on every pass of a drain is
    /// counted once per cause and not once per pass - nor again when a cause
    /// comes back after another, as it does when the limit changes mid-run.
    last_refusal: Option<(u64, u8)>,

    /// The error of a worker, or of the chase while earlier output is waiting,
    /// held until everything before it has been delivered.
    failed: Option<(u64, Error)>,
    complete: bool,
    cancelled: bool,
}

#[cfg(feature = "adaptive-stats")]
impl Drop for Lzma2AdaptiveDecoder {
    fn drop(&mut self) {
        if std::env::var_os("LZMA_ADAPTIVE_STATS").is_some() {
            std::eprintln!(
                "ADAPTIVE_STATS chase_bytes={} {:?}",
                self.chase_bytes,
                self.stats
            );
        }
    }
}

impl core::fmt::Debug for Lzma2AdaptiveDecoder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Lzma2AdaptiveDecoder")
            .field("dict_prop", &self.dict_prop)
            .field("threads", &self.threads)
            .field("ordered", &self.ordered)
            .field("in_flight_bytes", &self.in_flight_bytes())
            .field("pending_runs", &self.pending.len())
            .field("outstanding", &self.outstanding)
            .finish_non_exhaustive()
    }
}

impl Lzma2AdaptiveDecoder {
    /// A decoder for a raw LZMA2 stream with dictionary property byte
    /// `dict_prop`.
    ///
    /// No threads are created here, and none are created until the first run
    /// is actually dispatched to one.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedProps`] if `dict_prop > 40`.
    pub fn new(dict_prop: u8, options: &Lzma2MtOptions) -> Result<Self, Error> {
        if dict_prop > 40 {
            return Err(Error::UnsupportedProps);
        }
        Ok(Lzma2AdaptiveDecoder {
            #[cfg(feature = "adaptive-stats")]
            stats: Stats::default(),
            dict_prop,
            memory_limit: super::mt_memory_budget(options.memory_limit),
            charge_dic: false,
            dic_charge: 0,
            threads: options.threads.max(1),
            read_ahead: 0,
            hand_back_waits: false,
            ordered: true,
            chase: true,
            input_refused: false,
            segs: SegQueue::default(),
            input_done: false,
            from: core::panic::AssertUnwindSafe(None),
            scanner: Lzma2RunScanner::new(),
            pending: VecDeque::new(),
            stream_end: None,
            cursor_in: 0,
            cursor_out: 0,
            next_index: 0,
            runs_claimed: 0,
            st: None,
            st_wr: 0,
            st_in_run: false,
            st_lone_run: false,
            st_retired_end: 0,
            part: None,
            pool: None,
            outstanding: 0,
            outstanding_bytes: 0,
            ready: BTreeMap::new(),
            ready_cap: 0,
            emitted_out: 0,
            spare_out: Vec::new(),
            spare_cap: 0,
            window: None,
            spare_lent: Vec::new(),
            lent_max: 0,
            outstanding_lent: 0,
            ready_lent: 0,
            failed_window: core::panic::AssertUnwindSafe(None),
            window_err: core::panic::AssertUnwindSafe(None),
            failed_read: core::panic::AssertUnwindSafe(None),
            read_err: core::panic::AssertUnwindSafe(None),
            outstanding_unpacked: 0,
            outstanding_packed: 0,
            ready_bytes: 0,
            chase_bytes: 0,
            last_unpacked: 0,
            scan_reserve: MIN_BUF_BUDGET,
            last_packed: 0,
            #[cfg(feature = "crc")]
            plan: ChecksumPlan::none(),
            #[cfg(feature = "crc")]
            checks: Vec::new(),
            #[cfg(feature = "crc")]
            st_seg: None,
            ledger: AdaptiveLedger::default(),
            last_refusal: None,
            failed: None,
            complete: false,
            cancelled: false,
        })
    }

    /// As [`Lzma2AdaptiveDecoder::new`], with every run's output and the
    /// chase decoder's dictionary on the window's allocator when they are
    /// over the window's in-RAM limit.
    ///
    /// A lent buffer counts nothing against the memory limit, nor in
    /// [`held_bytes`](Self::held_bytes), [`parked_bytes`](Self::parked_bytes)
    /// or [`dispatch_cost`](Self::dispatch_cost): a run whose output is lent
    /// costs only its input. A worker asks for a window for its run only when
    /// no window a delivered run left behind is big enough; at most
    /// [`max_windows`](Self::max_windows) are alive at once, each at most
    /// [`Lzma2Decoder::max_worker_window_len`] bytes. A run whose output is
    /// longer than that, or over [`crate::WindowBacking::max_len`], goes to
    /// the chase decoder, whose buffer is the dictionary; a chase dictionary
    /// over the ceiling fails the decode with [`Error::MemoryLimit`]. An
    /// allocator's refusal fails the decode, in order, with
    /// [`Error::WindowAlloc`], and
    /// [`take_window_error`](Self::take_window_error) then hands back the
    /// allocator's own error; neither drops the decode to fewer threads or
    /// to RAM.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedProps`] if `dict_prop > 40`.
    pub fn with_window(
        dict_prop: u8,
        options: &Lzma2MtOptions,
        window: crate::WindowBacking,
    ) -> Result<Self, Error> {
        let mut d = Self::new(dict_prop, options)?;
        d.lent_max = Lzma2Decoder::max_worker_window_len(dict_prop)?;
        d.window = Some(window);
        Ok(d)
    }

    /// The most windows the backing can have lent to this decoder at once:
    /// one per thread, and one for the chase decoder's dictionary. After
    /// [`set_threads`](Self::set_threads) lowers the thread count, the
    /// windows of runs already out or landed are counted until those runs
    /// are handed over. Zero with no backing. Each window is at most
    /// [`Lzma2Decoder::max_worker_window_len`] bytes.
    #[must_use]
    pub fn max_windows(&self) -> usize {
        if self.window.is_none() {
            return 0;
        }
        let held = self.outstanding
            + self.ready.len()
            + usize::from(self.part.is_some())
            + self.spare_lent.len();
        self.threads.max(held) + 1
    }

    /// The allocator's own error behind the [`Error::WindowAlloc`] the
    /// decoder last failed with, once; `None` after any other error, or
    /// when it has been taken.
    pub fn take_window_error(&mut self) -> Option<crate::WindowAllocError> {
        self.window_err.0.take()
    }

    /// Reads the stream from `source` instead of having it fed: it starts at
    /// `offset` and takes up at most `len` bytes, [`u64::MAX`] when it simply
    /// ends at its end marker. Set it before anything is fed; there is then
    /// nothing to feed, and [`drain`](Self::drain) is called until it says
    /// [`DrainStatus::Finished`].
    ///
    /// A run that is fed is held whole, packed, until a worker has decoded
    /// it. Here whoever decodes a run reads it, `piece` bytes at a time into
    /// one buffer that size, so each thread holds its run's output and one
    /// piece. [`held_bytes`](Self::held_bytes), the limit and
    /// [`memory_limit`](Self::memory_limit) count that and not the run's
    /// packed length, and a run is decoded on a worker wherever the two fit.
    ///
    /// The runs are found from their chunk headers, which a drain reads on
    /// the calling thread, one small read per chunk, a run ahead of the one
    /// dispatched. Reads come from several threads at once, each for a run of
    /// its own.
    ///
    /// The output is what feeding the same bytes gives. Where a header cannot
    /// be read or is damaged, the run it is in is decoded on the calling
    /// thread, so everything that decodes before the damage is delivered
    /// before the error is. A source that fails fails the decode, in order,
    /// with [`Error::Read`], and [`take_read_error`](Self::take_read_error)
    /// hands back its own error; one that ends early gives
    /// [`Error::Truncated`].
    ///
    /// # Errors
    ///
    /// [`Error::Param`] if `piece` is zero, a source is already set or input
    /// has been fed; feeding after this is the same error.
    /// [`Error::Cancelled`] after [`cancel`](Self::cancel).
    pub fn set_source(
        &mut self,
        source: Arc<dyn ReadAt + Send + Sync>,
        offset: u64,
        len: u64,
        piece: usize,
    ) -> Result<(), Error> {
        if self.cancelled {
            return Err(Error::Cancelled);
        }
        if piece == 0 || self.from.0.is_some() || self.segs.end() != 0 || self.input_done {
            return Err(Error::Param);
        }
        self.from.0 = Some(RunSource::new(source, offset, len, piece));
        self.input_done = true;
        Ok(())
    }

    /// The source's own error behind the [`Error::Read`] the decoder last
    /// failed with, once; `None` after any other error, or when it has been
    /// taken.
    pub fn take_read_error(&mut self) -> Option<std::io::Error> {
        self.read_err.0.take()
    }

    /// What a run of `packed_len` bytes holds of its input at once.
    fn in_ram(&self, packed_len: u64) -> u64 {
        self.from.0.as_ref().map_or(packed_len, RunSource::piece)
    }

    /// The size input comes in: the caller's pieces, or the source's.
    fn piece(&self) -> u64 {
        self.from
            .0
            .as_ref()
            .map_or_else(|| self.segs.piece_size(), RunSource::piece)
            .max(MIN_PIECE)
    }

    /// The source's buffers being read into, and those parked.
    fn source_bytes(&self) -> (u64, u64) {
        self.from
            .0
            .as_ref()
            .map_or((0, 0), |f| (f.in_use(), f.parked()))
    }

    /// Whether a run of `unpacked_len` bytes is decoded into a lent window.
    fn lends(&self, unpacked_len: u64) -> bool {
        self.window
            .as_ref()
            .is_some_and(|w| usize::try_from(unpacked_len).is_ok_and(|n| w.covers(n)))
    }

    /// What a run of `unpacked_len` bytes holds in RAM for its output.
    fn out_ram(&self, unpacked_len: u64) -> u64 {
        if self.lends(unpacked_len) {
            0
        } else {
            unpacked_len
        }
    }

    // -- mode ---------------------------------------------------------------

    /// Sets the ceiling on threads used from the next run boundary onwards.
    ///
    /// One means the next run is decoded inline on the calling thread: no
    /// worker is woken, nothing is dispatched, and the output is handed to the
    /// sink straight out of the decoder's dictionary. Already-dispatched runs
    /// are not recalled; already-spawned workers stay parked on their channel
    /// and cost nothing until the count goes back up.
    pub fn set_threads(&mut self, threads: usize) {
        self.threads = threads.max(1);
        // Kept windows past the new ceiling go back now; those in runs out
        // or landed go as their runs are handed over.
        let landed = self.ready.len() + usize::from(self.part.is_some());
        let room = self.threads.saturating_sub(self.outstanding + landed);
        self.spare_lent.truncate(room);
    }

    /// Sets the threads the caller is reading ahead for, which may be more
    /// than the ceiling [`Lzma2AdaptiveDecoder::set_threads`] put in force: a
    /// caller that widens the decode as complete runs pile up in front of it
    /// has to be able to hand those runs over before it widens. Zero, the
    /// default, is the ceiling in force.
    ///
    /// The decoder works to a run pair per thread and refuses input past that
    /// (see [`Lzma2AdaptiveDecoder::memory_limit`]). For each thread read ahead
    /// for beyond the ceiling it keeps room for one more run's input as well,
    /// and nothing more: a run waiting for a worker holds its input and no
    /// output, and a wider ceiling, once set, counts that thread's pair in
    /// full. Without it, a caller widening on its backlog never has more than
    /// one run beyond the threads in force to show for its reading ahead, and
    /// widens a thread at a time on a stream of large runs. Nothing is
    /// dispatched beyond the ceiling, and the caller's own limit, which the
    /// pair bound never exceeds, is unchanged.
    pub fn set_read_ahead(&mut self, threads: usize) {
        self.read_ahead = threads;
    }

    /// Sets whether a drain hands control back rather than waiting for a
    /// worker. Off by default.
    ///
    /// A drain waits for a worker when there is nothing else it can do: the
    /// input is over, or the decoder is holding all its limit allows. A
    /// caller that may widen the decode while it waits cannot be heard
    /// there, because [`Lzma2AdaptiveDecoder::set_threads`] needs the
    /// decoder back: a wider ceiling is applied only once a run lands, and
    /// on a stream of large runs that is a whole run's decode at the old
    /// width for every widening. With this on, such a drain returns
    /// [`DrainStatus::Progress`] instead, having delivered whatever it could,
    /// and the caller waits where it can also listen, finishing with
    /// [`Lzma2AdaptiveDecoder::wait_for_worker`] when it has nothing to
    /// listen for. What is decoded, and in what order, is unchanged.
    pub fn set_hand_back_waits(&mut self, on: bool) {
        self.hand_back_waits = on;
    }

    /// The current thread ceiling.
    #[must_use]
    pub fn threads(&self) -> usize {
        self.threads
    }

    /// How many worker threads exist. Zero until the first dispatch.
    #[must_use]
    pub fn spawned_threads(&self) -> usize {
        self.pool.as_ref().map_or(0, Pool::spawned)
    }

    /// How many worker threads are running right now.
    ///
    /// Equal to [`Lzma2AdaptiveDecoder::spawned_threads`] until the decoder is
    /// cancelled or dropped, at which point it must fall to zero.
    #[must_use]
    pub fn live_threads(&self) -> usize {
        self.pool.as_ref().map_or(0, Pool::live)
    }

    /// Sets what each decoder - worker or chase - is to checksum over the
    /// bytes it produces, and where the consumer's boundaries fall.
    ///
    /// Takes effect for runs claimed after this call, so set it before the
    /// first [`Lzma2AdaptiveDecoder::drain`]. The checksums are computed
    /// wherever the bytes were produced and never on the thread draining the
    /// output; see [`crate::checksum`] for why that distinction is the
    /// whole point.
    #[cfg(feature = "crc")]
    pub fn set_checksum(&mut self, plan: &ChecksumPlan) {
        self.plan = plan.clone();
    }

    /// Everything checksummed since the last call.
    ///
    /// Entries appear as their runs finish, which with unordered delivery is
    /// not stream order; each carries its own absolute offset, so a
    /// [`crate::crc::CrcFolder`] can take them as they come. After the decode
    /// is complete this has returned one entry per run, tiling the output.
    #[cfg(feature = "crc")]
    pub fn take_checks(&mut self) -> Vec<BlockChecks> {
        if self.complete {
            self.close_st_seg();
        }
        core::mem::take(&mut self.checks)
    }

    /// Closes the chase decoder's open segment run, if it has one.
    #[cfg(feature = "crc")]
    fn close_st_seg(&mut self) {
        if let Some(seg) = self.st_seg.take() {
            let checks = seg.finish();
            if checks.len != 0 {
                self.checks.push(checks);
            }
        }
    }

    /// Whether the run at the cursor may be decoded on the calling thread
    /// while it is still arriving. On by default.
    ///
    /// The chase decoder is what lets output come out of a stream that is
    /// still being written: it decodes the run at the cursor chunk by chunk,
    /// without waiting for the whole of it. The price is that it holds the
    /// cursor while it does so, and no worker may claim a run until it is
    /// through, so a decoder that chases is a decoder that is not threading.
    ///
    /// For a stream that is already on disk that price buys nothing: the bytes
    /// are all there, and the only reason the run at the cursor is incomplete
    /// is that the caller has not fed the rest of it yet. Such a caller should
    /// turn chasing off, feed more, and let the workers have the whole run.
    ///
    /// Off does not mean never: a run too large for the memory limit, a run
    /// the chase has already started, a single-threaded decoder, and anything
    /// at all once [`end_of_input`](Lzma2AdaptiveDecoder::end_of_input) has
    /// been called are still decoded on the calling thread, because otherwise
    /// nothing would decode them. A complete stream proven to contain only
    /// one run also uses the calling thread when its dictionary is smaller
    /// than a whole-run output buffer: no parallel work could overlap it.
    pub fn set_chase(&mut self, chase: bool) {
        self.chase = chase;
    }

    /// Whether the chase decoder may take the run at the cursor.
    #[must_use]
    pub fn chases(&self) -> bool {
        self.chase
    }

    /// Delivers blocks in stream order (the default), or as soon as they are
    /// decoded.
    ///
    /// Unordered delivery suits a sink that writes by offset: a run whose
    /// bytes arrived early can be written out while an earlier run is still
    /// being decoded. Every block carries its output offset either way.
    pub fn set_ordered(&mut self, ordered: bool) {
        self.ordered = ordered;
    }

    // -- what the caller decides on -----------------------------------------

    /// Complete runs that have arrived and not yet been claimed: the backlog.
    #[must_use]
    pub fn pending_runs(&self) -> usize {
        self.pending.len()
    }

    /// The complete runs that have arrived and not yet been claimed.
    #[must_use]
    pub fn backlog(&self) -> impl ExactSizeIterator<Item = &Lzma2Run> {
        self.pending.iter()
    }

    /// How many runs have been handed to a decoder, by either path.
    #[must_use]
    pub fn runs_claimed(&self) -> u64 {
        self.runs_claimed
    }

    /// Where the memory is and why work was held back: see
    /// [`AdaptiveLedger`].
    ///
    /// The refusal counts are of runs, each counted once per cause however
    /// many times a drain found it still refused; the counts of incomplete
    /// runs and of refused input are of the occasions, because there is no
    /// run to count them against.
    #[must_use]
    pub fn ledger(&self) -> AdaptiveLedger {
        let parked = self.parked_bytes();
        AdaptiveLedger {
            input_bytes: self.input_held(),
            runs_out_bytes: self.outstanding_bytes,
            runs_waiting_bytes: self.ready_cap,
            parked_bytes: parked,
            peak_held_bytes: self.ledger.peak_held_bytes.max(self.holding()),
            runs_out: self.outstanding,
            runs_decoding: self.pool.as_ref().map_or(0, Pool::decoding),
            runs_waiting: self.ready.len() + usize::from(self.part.is_some()),
            ..self.ledger
        }
    }

    /// Raises the peak to what is held now. Called wherever holding can grow.
    fn mark_peak(&mut self) {
        let held = self.holding();
        if held > self.ledger.peak_held_bytes {
            self.ledger.peak_held_bytes = held;
        }
    }

    /// Counts the run at the cursor as held back for `why`, once.
    fn refuse(&mut self, why: Refusal) {
        let bit = 1u8 << why as u8;
        let seen = match self.last_refusal {
            Some((run, causes)) if run == self.next_index => causes,
            _ => 0,
        };
        if seen & bit != 0 {
            return;
        }
        self.last_refusal = Some((self.next_index, seen | bit));
        let l = &mut self.ledger;
        match why {
            Refusal::Busy => l.refused_busy += 1,
            Refusal::Room => l.refused_room += 1,
            Refusal::RoomChase => l.refused_room_chase += 1,
            Refusal::TooLarge => l.refused_too_large += 1,
        }
    }

    /// Samples the accounting for the diagnostic counters.
    #[cfg(feature = "adaptive-stats")]
    fn note_peak(&mut self) {
        self.mark_peak();
        let held = self.holding();
        if held > self.stats.peak_held {
            self.stats.peak_held = held;
        }
        self.stats.peak_buf_cap = self.stats.peak_buf_cap.max(self.segs.held_bytes());
        self.stats.peak_out_flight = self.stats.peak_out_flight.max(self.outstanding_bytes);
        self.stats.peak_ready = self.stats.peak_ready.max(self.ready_cap);
        self.stats.peak_spare = self.stats.peak_spare.max(self.spare_cap);
        self.stats.max_outstanding = self.stats.max_outstanding.max(self.outstanding as u64);
    }

    /// Samples the accounting for the diagnostic counters. Built away with
    /// them.
    #[cfg(not(feature = "adaptive-stats"))]
    fn note_peak(&mut self) {
        self.mark_peak();
    }

    /// Every byte of buffer the decoder is holding in use.
    ///
    /// The input buffer, the copy of each dispatched run's packed bytes, the
    /// buffer each run is being decoded into, and the decoded blocks waiting
    /// for their turn. Capacity throughout, not length: a buffer grown for a
    /// large run goes on holding that much memory until it is dropped, and a
    /// caller that asked for a limit wants to hear about it.
    ///
    /// It is always at least [`Lzma2AdaptiveDecoder::in_flight_bytes`], which
    /// counts the bytes rather than the buffers under them.
    ///
    /// What it leaves out is [`parked_bytes`](Self::parked_bytes): buffers
    /// the decode has finished with, kept to be filled again. The two are
    /// separate because they answer different questions. Parked capacity is
    /// memory, and the limit governs it: the decoder keeps this figure and
    /// the parked one together under
    /// [`memory_limit`](Lzma2AdaptiveDecoder::memory_limit). But it is not
    /// committed. The decoder gives it back whenever keeping it would refuse
    /// input, hold back a run, or exceed a limit
    /// [`set_memory_limit`](Lzma2AdaptiveDecoder::set_memory_limit) lowers.
    /// A caller deciding whether it can read the next run asks whether that
    /// run fits beside what is in use. Counting parked capacity as well
    /// refuses that run for memory the decoder would have released for it,
    /// and under a limit with room for two runs and not three it left a
    /// worker idle for every other run.
    ///
    /// What neither includes is the fixed cost of a decoder: the chase
    /// decoder's dictionary and each worker's, which are a function of the
    /// stream's dictionary size and the thread count rather than of how much
    /// is in flight, and which the limit therefore does not govern.
    ///
    /// Nor does it include anything the caller is holding: input it has read
    /// and not yet fed, a piece the decoder refused and handed back, output it
    /// has been handed and not yet written. A caller that keeps a queue of its
    /// own and wants one limit over both counts that queue itself, and tells
    /// the decoder what is left with
    /// [`set_memory_limit`](Lzma2AdaptiveDecoder::set_memory_limit).
    #[must_use]
    pub fn held_bytes(&self) -> u64 {
        self.input_held() + self.outstanding_bytes + self.ready_cap
    }

    /// The input pieces in use, fed or read.
    fn input_held(&self) -> u64 {
        self.segs.held_bytes() - self.segs.spare_bytes() + self.source_bytes().0
    }

    /// The buffers parked for reuse: output buffers kept for the next runs,
    /// and input pieces kept for the next reads.
    ///
    /// Memory the decoder holds, and governed by the limit together with
    /// [`held_bytes`](Self::held_bytes), but not committed to anything:
    /// see there for why the two are separate. Parking saves an allocation
    /// and a page fault per page when the next run or piece reuses the
    /// buffer. It never costs a dispatch or a piece of input that would fit
    /// without it.
    #[must_use]
    pub fn parked_bytes(&self) -> u64 {
        self.spare_cap + self.segs.spare_bytes() + self.source_bytes().1
    }

    /// Everything held, in use and parked: what the limit governs.
    fn holding(&self) -> u64 {
        self.held_bytes() + self.parked_bytes()
    }

    /// Bytes in flight: input buffered and not yet claimed, the runs workers
    /// are decoding, and output decoded but not yet handed over.
    ///
    /// This is a gauge of the work in the decoder, which is what a caller
    /// deciding how far to read ahead wants; it is not what the decoder is
    /// holding, which is [`Lzma2AdaptiveDecoder::held_bytes`] and, with
    /// [`Lzma2AdaptiveDecoder::parked_bytes`], is what the memory limit is
    /// kept under. Dispatch is refused rather than
    /// allowed to push *that* over [`Lzma2AdaptiveDecoder::memory_limit`]; a
    /// run too large to fit at all is decoded by the single-threaded path,
    /// which streams it, instead of stalling.
    ///
    /// A run whose output is lent through the backing of
    /// [`Lzma2AdaptiveDecoder::with_window`] counts here at its unpacked
    /// size all the same; [`Lzma2AdaptiveDecoder::in_flight_ram_bytes`]
    /// leaves it out.
    #[must_use]
    pub fn in_flight_bytes(&self) -> u64 {
        self.segs.len() + self.outstanding_unpacked + self.ready_bytes
    }

    /// As [`Lzma2AdaptiveDecoder::in_flight_bytes`], less the output of runs
    /// whose buffers are lent: the part of the work in the decoder that is
    /// in RAM. The two are equal with no backing.
    #[must_use]
    pub fn in_flight_ram_bytes(&self) -> u64 {
        self.segs.len()
            + (self.outstanding_unpacked - self.outstanding_lent)
            + (self.ready_bytes - self.ready_lent)
    }

    /// How much of the output was decoded by the chase decoder, on the thread
    /// that called [`drain`](Lzma2AdaptiveDecoder::drain), rather than by a
    /// worker.
    ///
    /// The chase decoder holds the cursor while it works, so a decoder that is
    /// chasing is a decoder that is not threading. A caller that expected its
    /// runs to go to workers can read this and find out that they did not, and
    /// how much of the stream that cost; nothing else it can see says so.
    #[must_use]
    pub fn chase_decoded_bytes(&self) -> u64 {
        self.chase_bytes
    }

    /// The limit [`Lzma2AdaptiveDecoder::held_bytes`] and
    /// [`Lzma2AdaptiveDecoder::parked_bytes`] are kept under together: the
    /// one the caller set, or one run pair per thread and two of the caller's
    /// pieces, whichever is the less.
    ///
    /// The second is the decoder's own, and it is what 7-Zip holds, give or
    /// take the pieces the input is held in: a thread
    /// decoding a run has that run's input and the buffer it decodes into,
    /// and a decoder with more runs than threads gains nothing from holding
    /// more than that. Capacity above it is not read-ahead the workers ever
    /// get to; it is input read early and output parked. So once the runs of
    /// the stream are known, the decoder works to that figure under any
    /// larger limit, an unlimited one included, and this reports it.
    ///
    /// After the thread ceiling or read-ahead shrinks, input already held
    /// may temporarily exceed that target. The reported limit also covers
    /// that input and the next permitted worker dispatch, while admission
    /// of new input still uses the smaller target. It never exceeds the
    /// caller's limit; lowering that limit below bytes already held stops
    /// further admission until enough of those bytes have been released.
    #[must_use]
    pub fn memory_limit(&self) -> u64 {
        let held = self.holding();
        let mut limit = self.limit().max(held);
        if let Some(&run) = self.pending.front()
            && self.room_with(held, run)
        {
            limit = limit.max(held.saturating_add(self.growth(run.unpacked_len)));
        }
        limit.min(self.runs_limit())
    }

    /// What the caller's limit leaves for everything but the dictionary.
    fn runs_limit(&self) -> u64 {
        self.memory_limit.saturating_sub(self.dic_charge)
    }

    /// The limit the decoder works to: the caller's, or the pair bound.
    fn limit(&self) -> u64 {
        self.runs_limit().min(self.pair_bound())
    }

    /// One run pair - its input and its output - for every thread, and one or
    /// two pieces. No bound at all before a run has been seen, because there is
    /// no pair to count yet; the scan reserve governs that stretch.
    ///
    /// The pieces are what holding input in the caller's pieces costs over
    /// holding it in a buffer a run long, which is what 7-Zip does. The runs
    /// out are held in whole pieces, and the span they make does not start or
    /// end on a piece boundary: the piece the first of them starts in has the
    /// end of the run before it, which is a piece at most, and the piece the
    /// caller is handing over runs past the last of them into the next.
    ///
    /// The piece is the size the caller reads in, not the last piece: the
    /// last piece of a stream is whatever was left over, and a bound that
    /// fell with it would put a decoder holding a pair per thread over its
    /// own limit with the last run in hand, which would then wait for a
    /// worker to land.
    ///
    /// A pair is never counted as less than two of the caller's pieces: on a
    /// stream of small runs the bound would otherwise be a few hundred
    /// kilobytes, which saves nothing worth having and starves the pipeline of
    /// the pieces it is fed in. The floor is the caller's piece and not a
    /// fixed size: a thread whose run sits inside one piece still holds that
    /// whole piece, so a pair counted at less than a piece in and a piece out
    /// refuses the piece the next run is in while every thread has work, and
    /// a caller reading in small pieces is held to what its pieces cost
    /// rather than to a figure written for large ones. The slack is the same
    /// piece, so a caller reading in 256 KiB pieces, as 7-Zip reads, is
    /// allowed the 256 KiB of overrun 7-Zip keeps and not a mebibyte.
    fn pair_bound(&self) -> u64 {
        let bytes = self.pair_bytes();
        if bytes == u64::MAX {
            return bytes;
        }
        // The bound is written in bytes of runs. What holding a piece costs
        // besides its bytes is real memory, counted against the caller's
        // limit, but no part of a pair: it is allowed here for as many
        // pieces as those bytes fill, and one more for a piece cut short, so
        // that a pair per thread is not refused for the bookkeeping of the
        // pieces it is held in. It follows the bound and not the pieces held,
        // so the bound stays what the runs make it.
        let piece = self.piece();
        let pieces = bytes.div_ceil(piece).saturating_add(1);
        bytes.saturating_add(pieces.saturating_mul(PIECE_OVERHEAD))
    }

    /// [`Self::pair_bound`] in bytes of runs alone, before the bookkeeping
    /// of the pieces they are held in.
    fn pair_bytes(&self) -> u64 {
        let (run_in, run_out) = self.run_pair();
        if run_in == 0 && run_out == 0 {
            return u64::MAX;
        }
        let piece = self.piece();
        let pair = run_in.saturating_add(run_out).max(piece.saturating_mul(2));
        // The runs already handed out count at their own sizes, and a run
        // landed and waiting its turn holds its slot's output; only the slots
        // with neither are reckoned at the run in hand. Otherwise a stream
        // whose runs vary would have the bound follow the last, small run
        // down under a large one still out, and the decoder would find itself
        // over its own limit for work it had already given away.
        let landed = self.ready.len() + usize::from(self.part.is_some());
        let idle = self.threads.saturating_sub(self.outstanding + landed);
        let in_hand = self
            .outstanding_packed
            .saturating_add(self.source_bytes().0)
            .saturating_add(self.outstanding_bytes)
            .saturating_add(self.ready_cap)
            .saturating_add(pair.saturating_mul(idle as u64));
        // Runs no larger than a piece already count a whole piece of input
        // each, which covers the piece shared with the run before; what is
        // left is the one piece the caller is handing over, as 7-Zip keeps one
        // block's worth of overrun past the runs in hand. Larger runs are held
        // in a span that starts and ends inside a piece, which costs both.
        let slack = if run_in <= piece {
            piece
        } else {
            piece.saturating_mul(2)
        };
        // Nothing is read ahead from a source: a run's input is read as it is
        // decoded.
        if self.from.0.is_some() {
            return pair
                .saturating_mul(self.threads as u64)
                .max(in_hand)
                .saturating_add(slack);
        }
        // Only idle active slots take runs from the front of pending. The
        // additional slots hold input only, at their own packed sizes: a
        // larger run behind small active runs must not inherit their bound.
        let ahead = self.read_ahead.saturating_sub(self.threads);
        let mut ahead_input = run_in.saturating_mul(ahead as u64);
        for run in self.pending.iter().skip(idle).take(ahead) {
            ahead_input = ahead_input.saturating_add(run.packed_len.saturating_sub(run_in));
        }
        // The scanner only queues complete runs. While filling an extra
        // slot, its open run can already exceed the preceding run's size.
        // Grow with the scanned bytes and the current header's payload;
        // slack admits the next header. Stop growing once all slots are full.
        //
        // This term has no ceiling of its own: an open run is as long as its
        // chunks say, so with `read_ahead > threads` the bound follows it up
        // to the run's whole packed size. What stops it is the caller's
        // memory limit, which every admission is checked against, and the
        // run ending, after which it is counted at its real size above. With
        // no memory limit a stream of one huge run is read ahead in full,
        // which is what read-ahead past the threads asks for.
        if self.pending.len() >= idle
            && self.pending.len() - idle < ahead
            && let Some(start) = self.scanner.open_run_offset()
        {
            let packed = self
                .scanner
                .in_position()
                .saturating_sub(start)
                .saturating_add(self.scanner.payload_remaining());
            ahead_input = ahead_input.saturating_add(packed.saturating_sub(run_in));
        }
        pair.saturating_mul(self.threads as u64)
            .max(in_hand)
            .saturating_add(ahead_input)
            .saturating_add(slack)
    }

    /// The packed and unpacked size of the run the decoder is reckoning with:
    /// the largest of the runs in the backlog the threads will take next, or
    /// the last one dispatched if that was larger.
    ///
    /// Not the front of the backlog alone: a small run at the front of large
    /// ones would have the bound fall under the input already held for the
    /// large ones behind it, and the decoder would refuse to dispatch any of
    /// them for want of room it had already given away.
    fn run_pair(&self) -> (u64, u64) {
        self.pending.iter().take(self.threads).fold(
            (self.last_packed, self.out_ram(self.last_unpacked)),
            |(run_in, run_out), r| {
                (
                    run_in.max(self.in_ram(r.packed_len)),
                    run_out.max(self.out_ram(r.unpacked_len)),
                )
            },
        )
    }

    /// Changes the limit [`Lzma2AdaptiveDecoder::held_bytes`] and
    /// [`Lzma2AdaptiveDecoder::parked_bytes`] are kept under, from the next
    /// feed or dispatch onwards. [`u64::MAX`] is none, which on a 32-bit
    /// target is 1 GiB, as for a new decoder.
    ///
    /// Parked capacity is given back at once, as far as the new limit needs:
    /// it is memory the decoder holds without having committed it, and a
    /// caller sharing one budget between its queue and the decoder has just
    /// spent that budget on its queue. Output buffers go before input pieces,
    /// and the output buffer the next dispatch would reuse goes last.
    ///
    /// For a caller whose own queue shares one budget with the decoder: it
    /// sets the decoder's limit to the budget less what its queue holds before
    /// each [`feed`](Lzma2AdaptiveDecoder::feed) or
    /// [`drain`](Lzma2AdaptiveDecoder::drain). Lowering it recalls nothing -
    /// runs already out stay out and input already taken stays taken - so
    /// [`held_bytes`](Lzma2AdaptiveDecoder::held_bytes) can sit above a
    /// lowered limit until those are done with. In the meantime input is
    /// refused and no run is dispatched, except that a run that no longer
    /// fits the limit at all is decoded on the calling thread rather than
    /// waited on, as it would have been under that limit from the start.
    pub fn set_memory_limit(&mut self, limit: u64) {
        self.memory_limit = super::mt_memory_budget(limit);
        self.fit_parked();
    }

    /// Counts the dictionary runs are decoded in on the calling thread against
    /// the memory limit. Off by default: the dictionary is then outside the
    /// limit, and a caller that has one budget for both sets it aside from the
    /// start.
    ///
    /// On, the runs have the whole limit for as long as they all go to
    /// workers. The first time one does not, the decoder waits until no run
    /// is out and none is waiting to be handed over, gives back what is parked
    /// over the smaller limit, and only then allocates the dictionary, which
    /// stays and is charged from there on: [`memory_limit`](Self::memory_limit)
    /// is lower by it. A dictionary that is lent
    /// ([`with_window`](Self::with_window)) is charged nothing.
    ///
    /// Every later run decoded on the calling thread waits for the runs
    /// before it as well, so what it decodes is never held behind them.
    ///
    /// Input that is fed cannot be given back when the dictionary is needed,
    /// so it is taken only up to what the dictionary would leave of the limit,
    /// from the first piece. The runs' output still has the whole limit beside
    /// it until the dictionary is there.
    ///
    /// The limit has to hold the dictionary and a piece of input. Under less,
    /// the decode goes on in just those, fed input being taken a piece at a
    /// time. Call it before anything is fed or drained.
    pub fn set_dictionary_charged(&mut self, on: bool) {
        self.charge_dic = on;
    }

    /// What the input has to leave of the limit for a dictionary that is to
    /// be charged and is not there yet. Nothing with a source, whose pieces
    /// are given back. See [`Self::set_dictionary_charged`].
    fn dictionary_to_come(&self) -> u64 {
        if !self.charge_dic || self.st.is_some() || self.from.0.is_some() {
            return 0;
        }
        // Properties with no dictionary size fail where it is allocated.
        self.chase_dictionary().unwrap_or(0)
    }

    /// Whether the decoder has run dry: nothing unclaimed at the cursor, no
    /// run out and no output waiting, so nothing will make room for input.
    fn is_dry(&self) -> bool {
        self.segs.piece_at(self.cursor_in).is_none()
            && self.outstanding == 0
            && self.ready.is_empty()
            && self.part.is_none()
    }

    /// Gives back what is parked over the limit.
    fn fit_parked(&mut self) {
        let over = self.holding().saturating_sub(self.runs_limit());
        if over > 0 {
            self.shed_parked(over, true);
        }
    }

    /// Whether the calling thread may decode now, or has to wait for the runs
    /// before the one it would take. See [`Self::set_dictionary_charged`].
    fn chase_may_step(&self) -> bool {
        !self.charge_dic
            || self.st_in_run
            || (self.outstanding == 0 && self.ready.is_empty() && self.part.is_none())
    }

    /// What dispatching a run of `unpacked_len` bytes to a worker would add to
    /// [`held_bytes`](Lzma2AdaptiveDecoder::held_bytes): the buffer the run is
    /// decoded into. That is the parked buffer the dispatch will reuse, when
    /// it is large enough, and a buffer the run's size otherwise.
    ///
    /// A caller gating its reads asks whether `held_bytes()`, the run's input
    /// and this fit its limit. That agrees with the decoder about when the
    /// next run can go: the decoder gives back the parked capacity a dispatch
    /// would not reuse before it refuses one (see
    /// [`held_bytes`](Lzma2AdaptiveDecoder::held_bytes)), so it dispatches
    /// wherever this says the run fits beside what is in use.
    ///
    /// Nothing for the output of a run that is lent through the backing of
    /// [`Lzma2AdaptiveDecoder::with_window`]. With a source there is the piece
    /// the run is read into as well.
    #[must_use]
    pub fn dispatch_cost(&self, unpacked_len: u64) -> u64 {
        let input = self.from.0.as_ref().map_or(0, RunSource::piece);
        if self.lends(unpacked_len) {
            return input;
        }
        input + unpacked_len.max(self.spare_out.last().map_or(0, |b| b.capacity() as u64))
    }

    /// What dispatching a run of `unpacked_len` bytes would add to
    /// everything held, parked capacity included: the buffer it is decoded
    /// into, less the parked buffer it moves out of the pool.
    fn growth(&self, unpacked_len: u64) -> u64 {
        self.out_ram(unpacked_len)
            .saturating_sub(self.spare_out.last().map_or(0, |b| b.capacity() as u64))
            .saturating_add(self.from.0.as_ref().map_or(0, RunSource::growth))
    }

    /// Gives back parked capacity until at least `want` bytes have gone or
    /// none is left, and returns what went.
    ///
    /// Output buffers first, newest kept: the next dispatch reuses the last
    /// one parked, and a run's input is read into a fresh piece or a parked
    /// one either way. Then input pieces. The last output buffer goes only
    /// when `all` is set, because a dispatch needs a buffer and freeing the
    /// one it would take only to allocate it again saves nothing.
    fn shed_parked(&mut self, want: u64, all: bool) -> u64 {
        let mut outputs = 0;
        if let Some(last) = self.spare_out.pop() {
            while outputs < want {
                let Some(buf) = self.spare_out.pop() else {
                    break;
                };
                outputs += buf.capacity() as u64;
                stat!(self.stats.shed_output_buffers += 1;);
            }
            self.spare_out.push(last);
        }
        self.spare_cap -= outputs;
        stat!(self.stats.shed_output_bytes += outputs;);
        let inputs = self.segs.shed_spare_down(want.saturating_sub(outputs));
        stat!(self.stats.shed_input_bytes += inputs;);
        let mut shed = outputs + inputs;
        if let Some(from) = self.from.0.as_mut() {
            shed += from.shed(want.saturating_sub(shed), all);
        }
        if all
            && shed < want
            && let Some(last) = self.spare_out.pop()
        {
            self.spare_cap -= last.capacity() as u64;
            shed += last.capacity() as u64;
            stat!(
                self.stats.shed_output_buffers += 1;
                self.stats.shed_output_bytes += last.capacity() as u64;
            );
        }
        shed
    }

    // -- input --------------------------------------------------------------

    /// Adds `data` to the stream and returns how much of it was taken.
    ///
    /// Never blocks and never decodes. Takes less than all of `data` only when
    /// the memory limit is reached, in which case the caller should drain and
    /// feed the rest.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Cancelled`] after [`Lzma2AdaptiveDecoder::cancel`].
    pub fn feed(&mut self, data: &[u8]) -> Result<usize, Error> {
        let take = self.room_to_take(data.len(), false)?;
        if take == 0 {
            return Ok(0);
        }
        // Into a buffer the decode has finished with where there is one: on a
        // stream of large runs this is the difference between faulting in
        // every page of the input once and faulting in none of them.
        // One whose capacity would take the room set aside for the dictionary
        // is let go instead.
        let spare = self.segs.take_spare();
        let to_come = self.dictionary_to_come();
        let spare = spare.filter(|b| {
            let held = self.input_held() + PIECE_OVERHEAD + b.capacity() as u64;
            to_come == 0 || held <= self.runs_limit().saturating_sub(to_come)
        });
        stat!(if spare.is_some() {
            self.stats.in_reused += 1;
        } else {
            self.stats.in_fresh += 1;
        });
        let mut buf = spare.unwrap_or_default();
        buf.clear();
        // In pieces of a size that repeats. A copy sized to whatever room
        // happens to be free makes every piece a different size, so a parked
        // one rarely fits the next and the allocator maps and unmaps a large
        // region per piece; a steady size means the same few allocations serve
        // the whole stream. A buffer already in hand is used to its capacity,
        // whatever that is - it is mapped either way.
        let take = take.min(PIECE_TARGET.max(buf.capacity()));
        stat!(self.stats.in_grown += u64::from(buf.capacity() < take););
        buf.try_reserve_exact(take).map_err(|_| Error::Alloc)?;
        buf.extend_from_slice(&data[..take]);
        self.segs.push_owned(buf);
        self.fit_parked_input();
        self.mark_peak();
        Ok(take)
    }

    /// Hands back an allocation the decode has finished with, emptied.
    ///
    /// A caller that hands buffers over with
    /// [`feed_owned`](Lzma2AdaptiveDecoder::feed_owned) has given the decoder
    /// the allocation, and reading the next piece into a fresh one costs a
    /// page fault per page. This returns one the decoder is done with, cleared
    /// and with its capacity intact, to be filled and handed over again.
    ///
    /// A piece the decoder or one of its workers is still reading is never
    /// returned here, and neither is a range a caller lent with
    /// [`feed_shared`](Lzma2AdaptiveDecoder::feed_shared), which was never the
    /// decoder's to give. `None` means there is nothing spare, and the caller
    /// should allocate.
    #[must_use]
    pub fn reclaim_piece(&mut self) -> Option<Vec<u8>> {
        let buf = self.segs.take_spare();
        stat!(self.stats.in_reclaimed += u64::from(buf.is_some()););
        buf
    }

    /// Adds a piece of the stream the decoder takes ownership of.
    ///
    /// Nothing is copied: the piece becomes the decoder's, workers are handed
    /// references to it rather than copies of the runs inside it, and it is
    /// freed when the cursor and every worker are past it.
    ///
    /// Returns `None` when the whole piece was taken, and the piece itself,
    /// unchanged, when there was no room for it - a caller that is refused
    /// should drain and offer the same piece again. It is all or nothing, so
    /// that the path that accepts never copies.
    ///
    /// The piece costs [`held_bytes`](Lzma2AdaptiveDecoder::held_bytes) its
    /// allocation's capacity, not its length, plus a fixed amount for the
    /// decoder's bookkeeping of a piece, and is admitted by that: a short
    /// piece in a large buffer is refused where its bytes alone would fit. A
    /// caller cutting a read short should copy a small piece into a buffer its
    /// size, or lend it with
    /// [`feed_shared`](Lzma2AdaptiveDecoder::feed_shared).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Cancelled`] after [`Lzma2AdaptiveDecoder::cancel`].
    pub fn feed_owned(&mut self, seg: Vec<u8>) -> Result<Option<Vec<u8>>, Error> {
        if self.cancelled {
            return Err(Error::Cancelled);
        }
        if seg.is_empty() {
            return Ok(None);
        }
        // Admitted by what holding it costs, which is the allocation and not
        // the bytes in it: that is what the queue charges, so a short piece in
        // a large buffer checked by its length would be taken under a limit
        // that has no room for it.
        let charge = seg.capacity();
        if self.room_to_take(charge, true)? < charge {
            return Ok(Some(seg));
        }
        self.segs.push_owned(seg);
        self.fit_parked_input();
        self.mark_peak();
        Ok(None)
    }

    /// Adds a piece of the stream the caller is keeping a reference to.
    ///
    /// The decoder holds its own reference to the same allocation for as long
    /// as any of it is unclaimed, so the caller may keep using the buffer
    /// elsewhere but must not write over the range it lent. What it costs the
    /// memory limit is the bytes lent, not the allocation, because the caller
    /// was holding that anyway.
    ///
    /// Returns `None` when the range was taken and the range itself when there
    /// was no room for it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Cancelled`] after [`Lzma2AdaptiveDecoder::cancel`],
    /// and [`Error::Param`] if the range is not inside the buffer.
    pub fn feed_shared(
        &mut self,
        seg: &Arc<Vec<u8>>,
        range: Range<usize>,
    ) -> Result<Option<Range<usize>>, Error> {
        if range.end > seg.len() || range.start > range.end {
            return Err(Error::Param);
        }
        let len = range.end - range.start;
        if self.room_to_take(len, true)? < len {
            return Ok(Some(range));
        }
        self.segs.push_shared(seg, range);
        self.fit_parked_input();
        self.mark_peak();
        Ok(None)
    }

    /// How much of an offered `len` bytes the decoder has room for.
    ///
    /// The one rule all three entry points share: let go of what the decode
    /// has finished with, then take what the input budget leaves, measured
    /// against what the queue is charged rather than what is still unclaimed -
    /// a piece the cursor is halfway through is whole memory until the whole
    /// of it has been claimed. A caller handing over a whole piece gets all of
    /// it or none of it, because half a buffer is not something it can hold
    /// back.
    ///
    /// A decoder that can do nothing with what it holds is allowed more than
    /// the budget. The budget keeps read-ahead from crowding out the decode by
    /// setting aside what every thread could want at once; when no thread
    /// wants anything, most of that is set aside against nothing, and
    /// refusing would not save memory - it would leave the caller with input
    /// to give and the decoder with nothing to do but chase it a step at a
    /// time on the calling thread. So the allowance is the same budget
    /// reckoned for one worker instead of all of them: enough to keep the
    /// reader going, and still a whole dispatch in reserve, which is what
    /// stops read-ahead from filling the limit and forcing the chase it was
    /// trying to avoid.
    ///
    /// Nothing here can refuse its way into a stall. The budget's floor is
    /// the run the decoder is waiting on, a header, and whatever is charged
    /// but already read, so there is always room for the bytes that complete
    /// that run - and a run larger than the limit is allowed for by the same
    /// floor, which is written in the run's size and not in the limit.
    fn room_to_take(&mut self, len: usize, whole: bool) -> Result<usize, Error> {
        if self.cancelled {
            return Err(Error::Cancelled);
        }
        if self.from.0.is_some() {
            return Err(Error::Param);
        }
        if len == 0 || self.complete {
            return Ok(0);
        }
        self.release_input();
        let mut take = self.input_room(len, whole);
        // Parked output is held for the next dispatch and nothing else, and
        // a dispatch needs input before it needs a buffer. Give buffers back,
        // all but the one the next dispatch reuses, rather than refuse the
        // input a run needs for capacity no run is using.
        while (take == 0 || (whole && take < len)) && self.spare_out.len() > 1 {
            self.shed_parked(1, false);
            take = self.input_room(len, whole);
        }
        // A limit that does not hold the charged dictionary and a piece would
        // refuse for good: a decoder that has run dry takes one piece.
        let short = |take: usize| take == 0 || (whole && take < len);
        if self.charge_dic && short(take) && self.is_dry() {
            self.shed_parked(u64::MAX, true);
            take = self.input_room(len, whole);
            if short(take) {
                take = if whole {
                    len
                } else {
                    len.min(MIN_PIECE as usize)
                };
            }
        }
        // Refused outright, that is: a part taken is input the decoder is
        // still reading, and the rest is offered again on the next turn.
        self.input_refused = take == 0 || (whole && take < len);
        if take < len {
            self.ledger.input_refusals += 1;
        }
        if whole && take < len {
            return Ok(0);
        }
        Ok(take)
    }

    /// How much of an offered `len` bytes the input budget has room for, with
    /// parked capacity where it stands. See [`Self::room_to_take`].
    fn input_room(&mut self, len: usize, whole: bool) -> usize {
        // Parked allocations do not stand in the way of the next piece: a copy
        // goes straight into one, so counting it twice - once where it sits
        // and again in the room the piece needs - would refuse input for
        // memory that is about to be the input.
        //
        // The piece offered costs its bookkeeping as well as its bytes, so
        // that is counted as held before its bytes are weighed.
        let held = self.segs.held_bytes() - self.segs.spare_bytes() + PIECE_OVERHEAD;
        let mut ceiling = self.buf_budget();
        if !self.has_work_in_hand() {
            ceiling = ceiling.max(self.buf_budget_for(1));
        }
        let mut room = ceiling.saturating_sub(held);
        // Before the scanner has seen a whole run there is no run size to
        // reckon a budget from, and how much input the first one needs is a
        // property of the stream, not of the limit. Rather than hand out half
        // the limit against that unknown - which a read-ahead caller takes
        // immediately and which is then the peak for the whole decode - the
        // scan reserve starts small and doubles each time the caller has
        // filled it and the decoder still has nothing to do with what it
        // holds. The stream's own first run is what stops the doubling: once
        // its size is known the ordinary budget takes over, so the peak
        // settles just above what finding that run actually cost.
        //
        // A caller handing over a whole piece needs room for all of it or it
        // is refused outright, so that is what the reserve has to reach for.
        let need = if whole { len as u64 } else { 1 };
        while room < need
            && self.known_run() == 0
            && !self.has_work_in_hand()
            && self.scan_reserve < self.input_free() / 2
        {
            self.scan_reserve = self
                .scan_reserve
                .saturating_mul(2)
                .min(self.input_free() / 2);
            let mut ceiling = self.buf_budget();
            if !self.has_work_in_hand() {
                ceiling = ceiling.max(self.buf_budget_for(1));
            }
            room = ceiling.saturating_sub(held);
        }
        let mut take = usize::try_from(room).unwrap_or(usize::MAX).min(len);
        if whole && take < len && !self.has_work_in_hand() {
            // A piece handed over whole cannot be cut down to the budget, and
            // the decoder has nothing else it could be getting on with, so the
            // only question left is whether the limit has room for it at all.
            // Anything narrower than that deadlocks a caller whose pieces are
            // a little larger than the budget happens to be - the budget is
            // written in run sizes, and before a run is known there are none.
            // Only for the first pieces, though: the point is to get a caller
            // that cannot cut its pieces up past a budget that is smaller than
            // one of them, not to let read-ahead take the limit and leave the
            // decode with no room to run in.
            let fits = self.input_free().saturating_sub(held);
            if len as u64 <= fits && held < (len as u64).saturating_mul(2) {
                take = len;
            }
        }
        if whole && take < len && self.short_of_a_run() {
            // The decoder is short of the run in hand: there is no complete
            // run at the cursor, and what it holds unclaimed is no more than
            // one run. The piece is what completes it, and the floor - the run
            // and a header - is only enough for it when the pieces happen to
            // end near the run's end. A piece that runs on into the next run
            // is refused by the floor, and under a tight limit the floor is
            // all the budget there is, so the caller is left holding the piece
            // the decode is waiting on. Take it whenever the limit itself has
            // room. This cannot read ahead without bound: once taken, the
            // decoder holds more than a run unclaimed and this stops applying
            // until the run is claimed.
            let len = len as u64;
            let free = self.input_free();
            if held.saturating_add(len) <= free {
                take = usize::try_from(len).unwrap_or(usize::MAX);
            }
        }
        take
    }

    /// Lets go of parked input if keeping it would hold more than the limit.
    ///
    /// The room a piece is admitted into does not count parked input, because
    /// a copy goes into a parked buffer rather than a new one. A piece handed
    /// over whole does not - it is the caller's own buffer - and a copy takes
    /// one parked buffer of however many there are, so once the piece is in,
    /// what is still parked is held on top of it. It is spare capacity and
    /// nothing else, and as much of it as would take the decoder past the
    /// limit goes; the rest is what the next pieces are read into.
    fn fit_parked_input(&mut self) {
        // A reader can acquire its next piece before a completed job returns
        // input. Keep one returned piece across that handoff instead of
        // freeing it and allocating it on the next read. This affects only
        // parked capacity; admission still uses the ordinary pair bound and
        // the caller's hard ceiling always wins.
        let retained_limit = self
            .limit()
            .saturating_add(self.segs.piece_size())
            .min(self.runs_limit());
        let over = self.holding().saturating_sub(retained_limit);
        if self.segs.spare_bytes() > 0 && over > 0 {
            // Read only by the counters, which `adaptive-stats` compiles in.
            #[cfg_attr(not(feature = "adaptive-stats"), allow(unused_variables))]
            let released = self.segs.shed_spare_down(over);
            stat!(self.stats.shed_input_bytes += released;);
        }
    }

    /// Whether the decoder has something to do that does not need more input.
    ///
    /// Anything outstanding or decoded is work: a worker finishing frees its
    /// buffer and a drain frees a block, and either lets the next feed in. So
    /// is a whole run in hand, which a worker can take.
    ///
    /// The chase is not work in this sense, though it can always be run.
    /// Counting it would make the decoder refuse the input that would let it
    /// dispatch, on the grounds that it could decode the stream one step at a
    /// time on the calling thread instead - which is precisely the outcome
    /// worth avoiding.
    fn has_work_in_hand(&self) -> bool {
        if self.outstanding > 0 || !self.ready.is_empty() {
            return true;
        }
        self.pending
            .front()
            .is_some_and(|r| r.in_offset + r.packed_len <= self.segs.end())
    }

    /// Whether the decoder is waiting on the rest of the run in hand: no
    /// complete run at the cursor, and no more than one run's worth of input
    /// held unclaimed. What it holds and cannot decode - the front of the
    /// piece the cursor is in, the pieces workers still read - is not counted:
    /// it is not the run in hand.
    fn short_of_a_run(&self) -> bool {
        let run = self.known_run();
        let at_cursor = self
            .pending
            .front()
            .is_some_and(|r| r.in_offset == self.cursor_in);
        run != 0 && !at_cursor && self.segs.len() <= run
    }

    /// What the limit leaves for input once everything else the decoder is
    /// holding is counted, and a charged dictionary that is not there yet.
    fn input_free(&self) -> u64 {
        let other = self.holding() - self.segs.held_bytes();
        let beside = self.runs_limit().saturating_sub(self.dictionary_to_come());
        self.limit().saturating_sub(other).min(beside)
    }

    /// The packed size of the run the decoder is about to claim, or zero
    /// before it has seen one. What every rule about the input buffer is
    /// written in terms of, and what none of them can be written without.
    fn known_run(&self) -> u64 {
        self.pending
            .front()
            .map_or(0, |r| r.packed_len)
            .max(self.last_packed)
    }

    /// The input's share of the limit, setting aside an output buffer for
    /// every slot that has none.
    ///
    /// A slot is a thread's run pair: the run's input, and the buffer it is
    /// decoded into. A slot with a run out has both, charged where they sit;
    /// a slot whose run has landed and is waiting its turn to be handed over
    /// still has its output, and that buffer is the one its next run will be
    /// decoded into once it is handed over and parked. Neither needs anything
    /// set aside. Only a slot with no output at all does, and for it the
    /// budget sets aside a buffer, not a pair: the input half of that slot's
    /// pair is exactly what this budget is for.
    ///
    /// Setting aside a whole pair for every thread, busy or not, counted the
    /// runs out twice and the read-ahead for the next run as well, and with
    /// most of the threads busy that left the input no share at all.
    /// Treating a slot whose output was waiting its turn as idle was the
    /// same mistake by one buffer: it held back the input for that slot's
    /// next run until the block was handed over, and a slot that is waiting
    /// on the input for its next run is a thread doing nothing.
    fn buf_budget(&self) -> u64 {
        let landed = self.ready.len() + usize::from(self.part.is_some());
        let idle = self
            .threads
            .saturating_sub(self.outstanding)
            .saturating_sub(landed);
        self.buf_budget_for(idle as u64)
    }

    /// The input's share of the limit when `slots` slots have no output
    /// buffer yet.
    fn buf_budget_for(&self, slots: u64) -> u64 {
        let free = self.input_free();
        let (run_in, run_out) = self.run_pair();
        // What the slots without a buffer will want once their runs are
        // dispatched, less what is parked for them already: parked output is
        // charged where it sits, and dispatch moves it rather than allocating.
        let reserve = run_out.saturating_mul(slots).saturating_sub(self.spare_cap);
        // Nothing is known about the runs yet: the scan reserve says how much
        // input to accept against that, and it is what grows when the scan
        // needs more. See `room_to_take`.
        let unknown = run_in == 0 && run_out == 0;
        // A run's packed bytes are not quite enough to claim it: the scanner
        // has to see where the next run starts before it will say the last one
        // is complete, so the floor carries a header's worth beyond it. Input
        // comes in the caller's pieces, so a header's worth is one piece. A
        // fixed mebibyte here was a mebibyte of read-ahead over a bound whose
        // slack is a 256 KiB piece: the input took the room the next run's
        // output needed, and a two-thread decode of 1 MiB runs waited on its
        // workers with a complete run in hand for half its wall time.
        //
        // And it carries what is charged but cannot be decoded - the front of
        // the piece the cursor is inside, and the pieces a worker has not let
        // go of. Without that the decoder stalls one run short every time: it
        // claims a run out of the middle of a piece, is charged for the whole
        // piece, and has no budget left for the bytes that would complete the
        // next one. This does not grow without bound, because a floor that
        // only ever admits the bytes the next run is short of keeps the pieces
        // it takes that small.
        let floor = self
            .segs
            .dead_bytes()
            .saturating_add(run_in)
            .saturating_add(self.segs.piece_size().max(MIN_PIECE));
        // Once the runs are known the limit is at most a pair per thread (see
        // `pair_bound`), so what the outputs are not owed is the input's: a
        // pair per thread is in plus out, and the outs are counted. Before
        // they are known the limit may be anything, and the scan reserve is
        // kept to half of what is free so that finding the first run cannot
        // take the room the first dispatch needs.
        let share = if unknown {
            self.scan_reserve.min(free / 2)
        } else {
            free.saturating_sub(reserve)
        };
        share.max(floor).min(free)
    }

    /// Declares that no more input is coming. A stream that then does not end
    /// with its end marker is reported as corrupt rather than waited on.
    pub fn end_of_input(&mut self) {
        self.input_done = true;
    }

    /// Stops the decode: workers finish whatever run they hold, are told to do
    /// no more, and are joined before this returns.
    pub fn cancel(&mut self) {
        self.cancelled = true;
        if let Some(p) = self.pool.as_mut() {
            p.shutdown();
        }
        self.pool = None;
        self.outstanding = 0;
        self.outstanding_bytes = 0;
        self.outstanding_unpacked = 0;
        self.outstanding_lent = 0;
        self.outstanding_packed = 0;
        if let Some(from) = self.from.0.as_mut() {
            from.clear();
        }
        // The pool is shut down above, so nothing else holds the input any
        // more and all of it can go at once.
        self.segs.clear();
    }

    // -- output -------------------------------------------------------------

    /// Blocks until a worker hands back a finished run, and takes it in.
    ///
    /// Returns false at once when no run is outstanding.
    ///
    /// [`drain`](Lzma2AdaptiveDecoder::drain) hands control back as soon as
    /// there is nothing it can do without more input, even with workers still
    /// decoding, so that the caller can feed the next run rather than wait for
    /// the last one. A caller whose read-ahead is already satisfied has nothing
    /// to feed and nothing else to do; without somewhere to wait it would call
    /// drain again, and again, for as long as the workers took. This is that
    /// place: one block, no poll interval, no deadline.
    ///
    /// Everything else a worker has already finished is taken in along with
    /// the run waited for. A run that failed is not reported here - the failure
    /// is held with the block it belongs to and comes out of the next drain, in
    /// order, exactly as it would have without this call.
    ///
    /// False also comes back when the outstanding run can no longer arrive: the
    /// decode was cancelled, or every worker has gone. A caller looping on this
    /// therefore cannot spin - the next drain turns that state into the error
    /// it is.
    pub fn wait_for_worker(&mut self) -> bool {
        if self.outstanding == 0 {
            return false;
        }
        self.collect(true)
    }

    /// Decodes as much as the bytes fed so far allow and hands each block to
    /// `sink` as `(output offset, bytes)`.
    ///
    /// Returns when there is nothing left to do without more input, when the
    /// stream is finished, or when a block has been delivered and the caller
    /// might want to reconsider the thread count. It blocks only while a
    /// worker is decoding and there is nothing else to get on with.
    ///
    /// # Errors
    ///
    /// Returns the located [`Error::CorruptRun`] for a run that does not
    /// decode, but only after every block before it has been delivered, so a
    /// caller writing by offset keeps what it has already written.
    pub fn drain<F>(&mut self, sink: F) -> Result<DrainStatus, Error>
    where
        F: FnMut(u64, &[u8]),
    {
        self.drain_impl(usize::MAX, sink)
    }

    /// As [`drain`](Lzma2AdaptiveDecoder::drain), but stops once `sink` has
    /// been handed `limit` bytes, keeping the rest of the block it was in the
    /// middle of for the next call.
    ///
    /// This is the shape a `Read` implementation wants: it is asked for as
    /// much as fits in a caller's buffer, which is rarely as much as a run of
    /// a parallel-encoded archive decodes to, and without a limit the
    /// difference has to be spilled into a growing buffer of its own. With
    /// one, the decoder's memory is a function of what is in flight rather
    /// than of what has been fed.
    ///
    /// A `limit` of zero delivers nothing. Ordering is unaffected: the part
    /// left over is the first thing the next call hands out.
    ///
    /// # Errors
    ///
    /// As [`drain`](Lzma2AdaptiveDecoder::drain).
    pub fn drain_upto<F>(&mut self, limit: usize, sink: F) -> Result<DrainStatus, Error>
    where
        F: FnMut(u64, &[u8]),
    {
        self.drain_impl(limit, sink)
    }

    fn drain_impl<F>(&mut self, limit: usize, mut sink: F) -> Result<DrainStatus, Error>
    where
        F: FnMut(u64, &[u8]),
    {
        if self.cancelled {
            return Err(Error::Cancelled);
        }
        let mut left = limit;
        let mut progress = false;
        loop {
            self.note_peak();
            self.scan()?;
            let mut did = self.collect(false);
            did |= self.emit(&mut sink, &mut left);
            if did {
                // A block landed or was handed over, and either one frees
                // room: input refused before it may well be taken now.
                self.input_refused = false;
            }
            self.check_failed()?;

            // The chase decoder must not steal a run that a worker could take,
            // or a decoder with four idle workers would do all the work on the
            // caller's thread. Dispatch also permits a proven lone run to
            // stream from its smaller dictionary: no other run can overlap.
            match self.dispatch()? {
                Dispatch::Sent => did = true,
                Dispatch::Busy => {}
                // Waited for below, as a busy worker is.
                Dispatch::Chase if !self.chase_may_step() => {}
                Dispatch::Chase => {
                    stat!(self.stats.chase_steps += 1;);
                    let step = self.chase_step(&mut sink, &mut left);
                    let step = if self.st_lone_run {
                        step.map_err(|error| locate(0, 0, error))
                    } else {
                        step
                    };
                    if step? {
                        did = true;
                    }
                }
                Dispatch::None => {
                    // The chase serialises the whole decoder: while it holds
                    // the cursor no worker may claim a run. That is the right
                    // trade only when there is nothing else in flight - the
                    // tail of an arriving stream.
                    //
                    // With a worker outstanding there is something to wait
                    // for, and waiting costs a fraction of a block while
                    // chasing costs the whole of one, so the chase stands
                    // aside. A caller that has turned chasing off stands aside
                    // for the *input* too: the run at the cursor is incomplete
                    // only because not all of it has been fed, and feeding the
                    // rest is cheaper than decoding it here. Once the input is
                    // over, waiting is waiting forever, so the chase takes it
                    // either way.
                    let busy = self.outstanding != 0;
                    // Waiting for input is only waiting if input can still be
                    // taken: at the memory limit `feed` refuses everything, so
                    // a decoder that waited there would wait forever.
                    //
                    // Nor is it waiting for input it has refused when nothing
                    // has freed room since. Before the first run is known the
                    // input budget is a guess, and a run larger than the limit
                    // is refused piece by piece until its end is seen, which
                    // with nothing out is never; the chase decodes what is
                    // held so the rest can come in.
                    //
                    // Parked capacity is not in the way: the next piece is
                    // copied into a parked one, and `room_to_take` gives
                    // parked output back before it refuses input. Counting
                    // either here would call a decoder full that has room
                    // waiting for the input.
                    let waiting_for_input = !self.chase
                        && !self.input_done
                        && !self.input_refused
                        && self.held_bytes() < self.limit();
                    if !busy && !waiting_for_input && self.chase_may_step() {
                        stat!(self.stats.chase_steps_none_arm += 1;);
                        if self.chase_step(&mut sink, &mut left)? {
                            did = true;
                        }
                    }
                }
            }

            progress |= did;

            if self.complete
                && self.outstanding == 0
                && self.ready.is_empty()
                && self.part.is_none()
            {
                // Nothing more can be fed and no run is left to decode, so
                // what is parked for the next piece or the next run never
                // will be used.
                self.segs.shed_spare();
                if let Some(from) = self.from.0.as_mut() {
                    from.clear();
                }
                self.spare_out.clear();
                self.spare_cap = 0;
                self.spare_lent.clear();
                return Ok(DrainStatus::Finished);
            }
            if left == 0 {
                // The caller's buffer is full. Whatever else could be decoded
                // waits for the next call, which starts with the part of the
                // block that did not fit.
                return Ok(DrainStatus::Progress);
            }
            if did {
                continue;
            }
            if self.outstanding != 0 {
                // A worker is busy and there is nothing else *here* to do.
                // Whether to wait for it depends on whether the caller has
                // something better to do: while input is still coming, handing
                // control back lets the next run be fed and given to the next
                // worker, where waiting here would decode one run at a time no
                // matter how many threads there are. Once the input is over,
                // or the memory limit means no more can be taken, there is
                // nothing better, so wait. Parked capacity does not fill the
                // limit: it is given back for the input.
                if !self.input_done && self.held_bytes() < self.limit() {
                    progress |= did;
                    return Ok(if progress {
                        DrainStatus::Progress
                    } else {
                        DrainStatus::NeedsMoreInput
                    });
                }
                // Not more input: the caller waits instead, where it can
                // also widen. See `set_hand_back_waits`.
                if self.hand_back_waits {
                    return Ok(DrainStatus::Progress);
                }
                if self.collect(true) {
                    continue;
                }
                return Err(Error::InternalFailure);
            }
            // The input ended without an end marker.
            if self.input_done && !self.complete {
                return Err(Error::Truncated);
            }
            return Ok(if progress {
                DrainStatus::Progress
            } else {
                DrainStatus::NeedsMoreInput
            });
        }
    }

    // -- the machinery ------------------------------------------------------

    /// Walks whatever headers have arrived since the last call.
    fn scan(&mut self) -> Result<(), Error> {
        if self.scanner.finished() && self.scanner.pending_runs() == 0 {
            return Ok(());
        }
        if self.from.0.is_some() {
            return self.scan_source();
        }
        // The scanner keeps its own position and its own state between
        // calls, so input that arrived in four pieces is walked as four
        // pieces: a header split across a boundary is resumed, not copied
        // together first.
        //
        // At most [`MAX_RUNS_AHEAD`] runs wait in `pending`, and as many in the
        // scanner, which stops at that many and keeps its place: a stream of
        // tiny runs is walked as fast as the runs are taken, not as fast as
        // it is fed. Each call goes on from where the last stopped.
        //
        // The chase reads the input itself and can be past the scanner, which
        // stopped for a full queue. A run it has already decoded is dropped
        // here, as it arrives: left in `pending` such runs would fill it and
        // stop the scan, and with no input at the cursor no decode step would
        // come to retire them.
        loop {
            self.drop_passed_runs();
            while self.pending.len() < MAX_RUNS_AHEAD && self.scanner.pending_runs() != 0 {
                reserve_run(&mut self.pending)?;
                if let Some(r) = self.scanner.next_run() {
                    self.pending.push_back(r);
                }
                self.drop_passed_runs();
            }
            if self.scanner.finished() || self.pending.len() >= MAX_RUNS_AHEAD {
                break;
            }
            let Some(piece) = self.segs.piece_at(self.scanner.in_position()) else {
                break;
            };
            if self.scanner.feed(piece)? == 0 && self.scanner.pending_runs() == 0 {
                break;
            }
        }
        if self.scanner.finished() {
            self.stream_end = Some(self.scanner.in_position());
        }
        Ok(())
    }

    /// Finds the next run in the source, if none is waiting to be taken.
    ///
    /// One run ahead and no further: a run waiting holds nothing, and the
    /// headers behind it are the same reads now or later.
    fn scan_source(&mut self) -> Result<(), Error> {
        self.drop_passed_runs();
        while self.pending.is_empty()
            && (!self.scanner.finished() || self.scanner.pending_runs() != 0)
        {
            if self.scanner.pending_runs() != 0 {
                reserve_run(&mut self.pending)?;
                if let Some(r) = self.scanner.next_run() {
                    self.pending.push_back(r);
                }
                // The calling thread can be past the headers already walked.
                self.drop_passed_runs();
                continue;
            }
            let Some(from) = self.from.0.as_mut() else {
                break;
            };
            if from.unscannable {
                break;
            }
            from.unscannable = from.step(&mut self.scanner).is_err();
        }
        if self.scanner.finished() {
            self.stream_end = Some(self.scanner.in_position());
        }
        Ok(())
    }

    /// Lets go of every piece of input the decode has finished with.
    ///
    /// Cheap, and cheap on purpose: a piece whose last byte is behind the
    /// cursor is dropped, and nothing else is touched. There is no front to
    /// move down and no capacity to shrink, because the pieces were never
    /// copied into anything.
    fn release_input(&mut self) {
        // Lzma2DecMt keeps each worker's input links for its next block.
        // A wave can return several runs at once. Retain its input share,
        // still charged inside the pair bound, instead of freeing most of
        // those pieces and allocating them again for the next wave. An eighth
        // of a two-thread pair bound held only half of one 1 MiB run.
        let piece = self.segs.piece_size().max(MIN_PIECE);
        let (run_in, _) = self.run_pair();
        // A lone chase consumes and refills one piece at a time. Keeping a
        // wave for configured but idle workers overlaps the live dictionary
        // with input nobody will reuse until the stream becomes parallel.
        let lone_chase = self.st_in_run && self.outstanding == 0;
        let reusable = if lone_chase {
            piece.saturating_mul(2)
        } else {
            run_in
                .max(piece)
                .saturating_mul(self.threads as u64)
                .saturating_add(piece)
        };
        let room = (self.limit() / 2).min(reusable);
        let slots = usize::try_from(room / piece)
            .unwrap_or(usize::MAX)
            .max(self.threads + 2);
        self.segs.set_park_budget(room, slots);
        if lone_chase {
            // Also release a previous parallel wave's excess when the stream
            // changes shape; changing the park budget only limits new spares.
            let excess = self.segs.spare_bytes().saturating_sub(room);
            self.segs.shed_spare_down(excess);
        }
        // The chase can decode past where the scanner stopped for a full
        // backlog of runs; the input from there on is the scanner's to walk
        // yet, and is kept until it has.
        let walked = if self.scanner.finished() {
            self.cursor_in
        } else {
            self.cursor_in.min(self.scanner.in_position())
        };
        self.segs.retain_from(walked);
    }

    /// Takes finished blocks off the pool, optionally waiting for one.
    fn collect(&mut self, block: bool) -> bool {
        let Some(pool) = self.pool.as_ref() else {
            return false;
        };
        let mut any = false;
        if block && let Some(d) = pool.collect() {
            self.accept(d);
            any = true;
        }
        // Each result can release its input immediately. No transient batch
        // allocation is needed to drain the completion channel.
        while let Some(d) = self.pool.as_ref().and_then(Pool::try_collect) {
            self.accept(d);
            any = true;
        }
        any
    }

    fn accept(&mut self, d: Done) {
        // Charged and refunded from the figures the job carries, so these
        // cannot drift or go below zero: the unpacked length is the run's own,
        // and the input is charged to the queue, never to the job.
        self.outstanding_unpacked -= d.unpacked_len as u64;
        if self.lends(d.unpacked_len as u64) {
            self.outstanding_lent -= d.unpacked_len as u64;
        }
        // The job's references are exactly the run's packed bytes.
        let packed: u64 = d.packed.iter().map(|s| s.bytes().len() as u64).sum();
        self.outstanding_packed -= packed;
        self.outstanding -= 1;
        self.outstanding_bytes -= d.held;
        // Dropping the job's references here is what lets the queue see that
        // the pieces this run spanned have no holder left.
        drop(d.packed);
        self.segs.sweep();
        let mut read_err = None;
        if let Some(mut read) = d.read
            && let Some(from) = self.from.0.as_mut()
        {
            read_err = read.err.take();
            from.give_back(read, self.threads);
        }
        match d.res {
            Ok(()) => {
                #[cfg(feature = "crc")]
                if let Some(c) = d.checks {
                    self.checks.push(c);
                }
                self.ready_cap += d.out.ram();
                self.ready_bytes += d.unpacked_len as u64;
                if d.out.is_lent() {
                    self.ready_lent += d.unpacked_len as u64;
                }
                self.ready
                    .insert(d.out_offset, (d.out_offset, d.out, d.unpacked_len));
                self.mark_peak();
            }
            Err(e) => {
                self.recycle(d.out);
                let located = locate(d.index, d.out_offset, e);
                match &self.failed {
                    Some((off, _)) if *off <= d.out_offset => {}
                    _ => {
                        self.failed = Some((d.out_offset, located));
                        self.failed_window.0 = d.window_err;
                        self.failed_read.0 = read_err;
                    }
                }
            }
        }
    }

    /// Hands out every block whose turn has come, up to `left` bytes.
    ///
    /// A block that does not fit in what is left is cut: the rest stays in
    /// [`Self::part`] and is the first thing the next call delivers, so a
    /// limited drain changes how the output is sliced and nothing else.
    fn emit<F: FnMut(u64, &[u8])>(&mut self, sink: &mut F, left: &mut usize) -> bool {
        let mut any = false;
        loop {
            if *left == 0 {
                break;
            }
            if let Some((off, buf, len, sent)) = self.part.as_mut() {
                let take = (*len - *sent).min(*left);
                sink(*off + *sent as u64, &buf[*sent..*sent + take]);
                *sent += take;
                *left -= take;
                self.ready_bytes -= take as u64;
                if buf.is_lent() {
                    self.ready_lent -= take as u64;
                }
                any = true;
                if *sent == *len {
                    let (_, buf, _, _) = self.part.take().expect("just borrowed");
                    self.ready_cap -= buf.ram();
                    self.recycle(buf);
                }
                continue;
            }
            let key = if self.ordered {
                match self.ready.first_key_value() {
                    Some((k, _)) if *k == self.emitted_out => *k,
                    _ => break,
                }
            } else {
                match self.ready.first_key_value() {
                    Some((k, _)) => *k,
                    None => break,
                }
            };
            let (off, buf, len) = self.ready.remove(&key).expect("just looked it up");
            let take = len.min(*left);
            self.ready_bytes -= take as u64;
            if buf.is_lent() {
                self.ready_lent -= take as u64;
            }
            sink(off, &buf[..take]);
            *left -= take;
            if off == self.emitted_out {
                // The whole block counts as claimed even when only part of it
                // has been handed over: the rest is held here, ahead of
                // everything else, so nothing can overtake it.
                self.emitted_out = off + len as u64;
            }
            if take == len {
                self.ready_cap -= buf.ram();
                self.recycle(buf);
            } else {
                // Still counted: the block moves from `ready` to `part`, and
                // the buffer under it is held either way.
                self.part = Some((off, buf, len, take));
            }
            any = true;
        }
        any
    }

    /// Whether all the output before `off` has been handed over. A block cut
    /// by a limited drain counts as emitted whole, so what is left of it is
    /// asked about too.
    fn delivered_to(&self, off: u64) -> bool {
        self.emitted_out >= off && self.part.is_none()
    }

    fn check_failed(&mut self) -> Result<(), Error> {
        if let Some((off, e)) = self.failed {
            // In order, everything before the bad run has now been delivered;
            // out of order there is nothing to wait for.
            if !self.ordered || self.delivered_to(off) {
                self.cancel();
                self.cancelled = false;
                self.window_err.0 = self.failed_window.0.take();
                self.read_err.0 = self.failed_read.0.take();
                return Err(e);
            }
        }
        Ok(())
    }

    /// Parks an output buffer for the next run, or lets it go. A window is
    /// kept while the runs out, landed and kept number fewer than the
    /// threads, and otherwise goes back to its allocator.
    fn recycle(&mut self, buf: DicBuf) {
        let buf = match buf {
            DicBuf::Owned(v) => v,
            lent => {
                let landed = self.ready.len() + usize::from(self.part.is_some());
                if self.outstanding + landed + self.spare_lent.len() < self.threads {
                    self.spare_lent.push(lent);
                }
                return;
            }
        };
        // The run at the cursor is what the buffer would be reused for. When
        // there is none - a caller feeding one run at a time has nothing in
        // the backlog most of the time - the last run dispatched says what the
        // runs of this stream are like. A chase step writes at most one step's
        // worth, so a buffer that size is worth keeping either way.
        let want = self
            .pending
            .front()
            .map_or(self.last_unpacked, |r| r.unpacked_len)
            .max(OUT_STEP_ST as u64);
        let held = self.spare_out.len();
        // Keep one output per slot across active, landed and parked runs.
        // A lowered thread ceiling can leave surplus slots from the old
        // width; release those as their output is delivered.
        let landed = self.ready.len() + usize::from(self.part.is_some());
        let surplus = self.outstanding + landed + held >= self.threads;
        if !surplus && self.worth_parking(buf.capacity(), want, held) {
            stat!(self.stats.parked_out += 1;);
            self.spare_cap += buf.capacity() as u64;
            self.spare_out.push(buf);
        } else {
            stat!(self.stats.dropped_out += 1;);
            stat!(self.stats.surplus_out += u64::from(surplus););
        }
    }

    // Recycling avoids an allocation and page faults when the buffer fits
    // the next run. Drop oversized buffers
    // when the stream changes shape rather than retaining a large old run.
    // Retain at most the output half of the pair bound and one buffer per
    // worker, as Lzma2DecMt_MtCallback_PreCode does. Spare capacity remains
    // charged and is shed before it can prevent a dispatch.
    // Keep the last suitable buffer even under a narrow allowance so that
    // single-run streaming can still recycle its output.
    fn worth_parking(&self, cap: usize, want: u64, held: usize) -> bool {
        let cap = cap as u64;
        if want != 0 && cap > want.saturating_mul(2) {
            return false;
        }
        if held == 0 {
            return true;
        }
        let cap_room = (self.limit() / 2).min(
            want.max(OUT_STEP_ST as u64)
                .saturating_mul(self.threads as u64),
        );
        self.spare_cap + cap <= cap_room
    }

    /// Takes a parked output buffer, if there is one.
    fn take_out(&mut self) -> Vec<u8> {
        match self.spare_out.pop() {
            Some(b) => {
                self.spare_cap -= b.capacity() as u64;
                b
            }
            None => Vec::new(),
        }
    }

    /// Sends the run at the cursor to a worker, if that is the right thing to
    /// do with it.
    fn dispatch(&mut self) -> Result<Dispatch, Error> {
        if self.complete || self.failed.is_some() {
            return Ok(Dispatch::None);
        }
        if self.threads <= 1 {
            stat!(self.stats.chase_threads1 += 1;);
            return Ok(Dispatch::Chase);
        }
        if self.st_in_run {
            stat!(self.stats.chase_st_in_run += 1;);
            return Ok(Dispatch::Chase);
        }
        let Some(run) = self.pending.front().copied() else {
            stat!(self.stats.none += 1;);
            self.ledger.refused_incomplete += 1;
            return Ok(Dispatch::None);
        };
        if run.in_offset != self.cursor_in {
            stat!(self.stats.none += 1;);
            self.ledger.refused_incomplete += 1;
            return Ok(Dispatch::None);
        }
        // The end marker proves this is the stream's only run. There is no
        // parallel work to overlap, so use the existing dictionary-streaming
        // path when its dictionary is smaller than a whole-run output buffer.
        // Keep short runs on the bounded worker buffer, and never infer this
        // from a dictionary-size heuristic while more input may still arrive.
        if self.cursor_in == 0
            && self.pending.len() == 1
            && self.stream_end.is_some()
            && run.unpacked_len
                > u64::from(crate::lzma2::frame::dic_size_from_prop_full(self.dict_prop))
        {
            self.st_lone_run = true;
            return Ok(Dispatch::Chase);
        }
        // C: MtDec_ThreadFunc2 keeps its slot until ordered Write completes.
        // A completed buffer still owns that slot until the caller consumes
        // it; dispatching ahead of delivery otherwise grows a second wave of
        // output allocations only to discard them when the first wave lands.
        let occupied = self.outstanding + self.ready.len() + usize::from(self.part.is_some());
        if occupied >= self.threads {
            stat!(self.stats.busy += 1;);
            self.refuse(Refusal::Busy);
            return Ok(Dispatch::Busy);
        }
        // A run no buffer on this target can hold decodes in its dictionary.
        let Ok(unpacked) = usize::try_from(run.unpacked_len) else {
            stat!(self.stats.chase_too_big += 1;);
            self.refuse(Refusal::TooLarge);
            return Ok(Dispatch::Chase);
        };

        // A run that cannot fit inside the limit at all is left to the
        // single-threaded path, which streams it out of its dictionary a
        // megabyte at a time. Waiting for room that will never appear would be
        // a deadlock, and buffering it anyway would be a lie about the limit.
        //
        // A run needs a buffer to decode into and a copy of its packed bytes,
        // both of which the accounting counts for as long as the worker has
        // them. What it costs on top of what is already held, though, is only
        // what the buffers it will reuse do not already cover: those are parked
        // capacity, counted where they sit, and dispatch moves them rather than
        // allocating more.
        // A lent output costs no RAM, so only the input counts; one over the
        // backing's ceiling cannot be lent, and the chase decoder, whose
        // dictionary may be smaller, takes it.
        // Nor is one longer than a worker's window for this dictionary: the
        // stream's own sizes never set how much is lent.
        let unlendable = self.lends(run.unpacked_len)
            && (unpacked > self.lent_max
                || !self.window.as_ref().is_some_and(|w| w.admits(unpacked)));
        let size = self.out_ram(run.unpacked_len) + self.in_ram(run.packed_len);
        if unlendable || size > self.limit() {
            stat!(self.stats.chase_too_big += 1;);
            self.refuse(Refusal::TooLarge);
            return Ok(Dispatch::Chase);
        }
        // The calling thread is in no run here, so a worker can have its
        // buffer.
        if let Some(from) = self.from.0.as_mut() {
            from.rest();
        }
        if !self.room_for(run) && self.shed_for(run) {
            stat!(self.stats.shed += 1;);
            self.ledger.sheds += 1;
        }
        if !self.room_for(run) {
            // Room appears when an outstanding block lands. If none is
            // outstanding there is nothing to wait for, so the chase decoder
            // takes it and streams it instead.
            stat!(self.stats.refused_held += self.holding(););
            return Ok(if self.outstanding == 0 {
                stat!(self.stats.chase_no_room += 1;);
                self.refuse(Refusal::RoomChase);
                Dispatch::Chase
            } else {
                stat!(self.stats.busy += 1;);
                self.refuse(Refusal::Room);
                Dispatch::Busy
            });
        }

        let claim = if self.from.0.is_some() {
            Vec::new()
        } else if let Some(claim) = self
            .segs
            .claim(run.in_offset..run.in_offset + run.packed_len)
        {
            claim
        } else {
            return Ok(Dispatch::None);
        };

        let pool = match self.pool.as_mut() {
            Some(p) => p,
            None => {
                self.pool = Some(Pool::new(self.dict_prop));
                self.pool.as_mut().expect("just set")
            }
        };
        if pool.spawned() < self.threads && pool.spawned() <= self.outstanding {
            pool.grow();
        }
        if pool.spawned() == 0 {
            // No thread could be created; fall back to decoding inline.
            stat!(self.stats.chase_pool_empty += 1;);
            return Ok(Dispatch::Chase);
        }

        let lent = self.lends(run.unpacked_len);
        let (out, held) = if lent {
            // A window a delivered run left behind, if one is big enough;
            // otherwise the worker asks for one. Lent memory holds no RAM.
            let i = self.spare_lent.iter().position(|b| b.len() >= unpacked);
            let out = i.map_or_else(DicBuf::default, |i| self.spare_lent.swap_remove(i));
            let occupied = self.outstanding + self.ready.len() + usize::from(self.part.is_some());
            if i.is_none() && occupied + self.spare_lent.len() >= self.threads {
                // None fits and every slot has a window: one is released, so
                // the worker's ask does not put out more windows than slots.
                self.spare_lent.pop();
            }
            (out, 0)
        } else {
            self.owned_out(unpacked, run.unpacked_len)?
        };

        let read = match self.from.0.as_mut() {
            Some(from) => Some(from.claim(run)?),
            None => None,
        };

        let pool = self.pool.as_mut().expect("checked above");
        pool.dispatch(Job {
            #[cfg(feature = "crc")]
            plan: self.plan.clone(),
            index: self.next_index,
            out_offset: run.out_offset,
            unpacked_len: unpacked,
            packed: claim,
            read,
            out,
            window: if lent { self.window.clone() } else { None },
            held,
        })?;
        self.dispatched(run, held);
        if lent {
            self.outstanding_lent += run.unpacked_len;
        }
        Ok(Dispatch::Sent)
    }

    /// An owned output buffer for a run of `unpacked` bytes, and what the
    /// job is charged for it.
    fn owned_out(&mut self, unpacked: usize, unpacked_len: u64) -> Result<(DicBuf, u64), Error> {
        let mut out = self.take_out();
        // The buffer is sized here, on the thread that will free it, rather
        // than grown by the worker. The allocator keeps the memory a thread
        // frees in that thread's own arena when another thread allocated it,
        // so a buffer grown on a worker and dropped here leaves its pages
        // behind in the worker's arena, which the limit does not see and
        // nothing reuses. The worker still writes every page, so this moves
        // the allocation and not the cost of faulting the buffer in.
        if out.capacity() < unpacked {
            out = Vec::new();
            out.try_reserve_exact(unpacked).map_err(|_| Error::Alloc)?;
            stat!(
                self.stats.out_allocations += 1;
                self.stats.out_allocated_bytes += out.capacity() as u64;
            );
        }
        // What the job costs while the worker has it. Its input costs nothing
        // here: the worker was handed references to input the queue is
        // already charged for, and the queue goes on charging for it until
        // the worker lets go. What is left is the buffer the run is decoded
        // into, which will be grown to the run's length if it is not there
        // already, so it is charged for whichever is the larger.
        let held = (out.capacity() as u64).max(unpacked_len);
        Ok((DicBuf::Owned(out), held))
    }

    /// Books a run handed to a worker, charged `held` for its output.
    fn dispatched(&mut self, run: Lzma2Run, held: u64) {
        stat!(self.stats.sent += 1;);
        stat!(self.stats.worker_bytes += run.unpacked_len;);
        self.outstanding_unpacked += run.unpacked_len;
        // From a source, the piece in use is counted where it is held.
        if self.from.0.is_none() {
            self.outstanding_packed += run.packed_len;
        }
        self.outstanding += 1;
        self.outstanding_bytes += held;
        self.last_unpacked = run.unpacked_len;
        self.last_packed = self.in_ram(run.packed_len);
        self.next_index += 1;
        self.runs_claimed += 1;
        self.pending.pop_front();
        self.cursor_in += run.packed_len;
        self.cursor_out += run.unpacked_len;
        self.note_end();
        self.release_input();
        self.mark_peak();
    }

    /// Whether there is room to hand `run` to a worker.
    ///
    /// A run needs a buffer to decode into, which the accounting counts for
    /// as long as the worker has it. Its input costs nothing on top: the
    /// worker reads the pieces the queue is holding anyway. What the buffer
    /// costs on top of what is already held is only what the one it will reuse
    /// does not already cover, because that is parked capacity, counted where
    /// it sits, and dispatch moves it rather than allocating more.
    ///
    /// Under the caller's limit, always. Under the pair bound, a thread under
    /// the ceiling with no run is not kept idle by input read ahead behind the
    /// run it would take: that input was taken under a bound that counted it,
    /// for a read-ahead or a ceiling that has since come down, and it is
    /// handed out a run at a time as threads come free whether this run goes
    /// or not. Counted against the run, it left one thread of four idle for a
    /// whole run's decode each time a caller widened past the read-ahead it
    /// had asked for. Nothing more is taken in until the decoder is back under
    /// the bound, so what is held over it is input already held and never
    /// more.
    fn room_for(&self, run: Lzma2Run) -> bool {
        self.room_with(self.holding(), run)
    }

    /// [`Self::room_for`], with `held` in place of what is held now.
    fn room_with(&self, held: u64, run: Lzma2Run) -> bool {
        let after = held.saturating_add(self.growth(run.unpacked_len));
        if after <= self.limit() {
            return true;
        }
        if after > self.runs_limit() {
            return false;
        }
        let landed = self.ready.len() + usize::from(self.part.is_some());
        if self.outstanding + landed >= self.threads {
            return false;
        }
        let behind: u64 = self.pending.iter().skip(1).map(|r| r.packed_len).sum();
        after.saturating_sub(behind) <= self.pair_bound()
    }

    /// Gives back the parked capacity a dispatch of `run` would not reuse, if
    /// that is what stands between it and the limit. Returns whether anything
    /// was given back.
    ///
    /// Parking is for saving an allocation and a page fault per page; it is
    /// not worth a refused dispatch, which costs a worker its whole run. The
    /// dispatch reuses the last output buffer parked and no input buffer at
    /// all, so every other output buffer and every parked input piece is
    /// capacity standing in the run's way. It goes only when going is enough
    /// to let the run through: a dispatch that would be refused anyway keeps
    /// its pools for the runs after it.
    fn shed_for(&mut self, run: Lzma2Run) -> bool {
        let keep = self.spare_out.last().map_or(0, |b| b.capacity() as u64);
        // Of a source's parked buffers the run takes one.
        let pieces = self.source_bytes().1;
        let unused =
            self.spare_cap - keep + self.segs.spare_bytes() + pieces.saturating_sub(self.in_ram(0));
        if unused == 0 {
            return false;
        }
        if !self.room_with(self.holding() - unused, run) {
            return false;
        }
        // Over the limit by this much with everything parked still held.
        // Only the deficit goes: dropping the whole wave forces the runs
        // after this one to allocate the same buffers again.
        let over = self
            .holding()
            .saturating_add(self.growth(run.unpacked_len))
            .saturating_sub(self.limit());
        self.shed_parked(over, false);
        true
    }

    /// What the chase decoder's dictionary takes in RAM.
    fn chase_dictionary(&self) -> Result<u64, Error> {
        let len = Lzma2Decoder::capped_props(self.dict_prop, u32::MAX)?.dic_buf_size();
        let lent = self.window.as_ref().is_some_and(|w| w.covers(len));
        Ok(if lent { 0 } else { len as u64 })
    }

    /// The chase decoder, its dictionary lent when the backing covers it.
    fn chase_decoder(&mut self) -> Result<Lzma2Decoder, Error> {
        let prop = Lzma2Decoder::capped_props(self.dict_prop, u32::MAX)?;
        match crate::window::lend(self.window.as_ref(), prop.dic_buf_size()) {
            Ok(Some(mem)) => Lzma2Decoder::with_caller_dic(prop, mem),
            Ok(None) => Lzma2Decoder::new(self.dict_prop),
            Err(r) => {
                let (e, source) = r.into_parts();
                self.window_err.0 = source;
                Err(e)
            }
        }
    }

    /// [`Self::st_step`], with its error held as a worker's is while the
    /// output before it has not all been delivered: runs still out with
    /// workers, or landed and waiting to be handed over.
    /// [`Self::check_failed`] reports it when its turn comes.
    fn chase_step<F: FnMut(u64, &[u8])>(
        &mut self,
        sink: &mut F,
        left: &mut usize,
    ) -> Result<bool, Error> {
        self.st_step(sink, left).or_else(|e| {
            if !self.ordered || self.delivered_to(self.cursor_out) {
                return Err(e);
            }
            self.failed = Some((self.cursor_out, e));
            self.failed_window.0 = self.window_err.0.take();
            self.failed_read.0 = self.read_err.0.take();
            Ok(true)
        })
    }

    /// Decodes on the calling thread: one step of at most
    /// [`OUT_STEP_ST`] bytes, over whatever input has arrived.
    ///
    /// This is the chase path. It decodes a run whose tail has not arrived
    /// yet, chunk by chunk, and keeps its state between calls, so there is no
    /// need to wait for a run to be complete before starting on it.
    fn st_step<F: FnMut(u64, &[u8])>(
        &mut self,
        sink: &mut F,
        left: &mut usize,
    ) -> Result<bool, Error> {
        if self.complete || self.failed.is_some() || *left == 0 {
            return Ok(false);
        }
        if let Some(from) = self.from.0.as_mut() {
            if let Err((e, source)) = from.fill(self.cursor_in) {
                self.read_err.0 = source;
                return Err(e);
            }
        } else if self.segs.piece_at(self.cursor_in).is_none() {
            return Ok(false);
        }
        if self.st.is_none() {
            if self.charge_dic {
                self.dic_charge = self.chase_dictionary()?;
                self.fit_parked();
            }
            self.st = Some(self.chase_decoder()?);
            self.st_wr = 0;
        }
        let dec = self.st.as_mut().expect("just built");

        let dic_pos = dec.dic_pos();
        // A step is capped by what the caller still has room for as well as by
        // the step size, so a limited drain never decodes bytes it cannot hand
        // over and would have to hold.
        let step = OUT_STEP_ST.min(*left);
        let mut limit = dec.dic_buf_size();
        if limit - self.st_wr > step {
            limit = self.st_wr + step;
        }
        // One contiguous piece per step. The block decoder keeps its state
        // between calls, so a run spanning four pieces is decoded in four
        // steps and nothing is copied to make it look like one.
        let piece = match self.from.0.as_ref() {
            Some(from) => from.bytes_at(self.cursor_in),
            None => self.segs.piece_at(self.cursor_in),
        }
        .expect("checked above");
        let (used, status) = dec.decode_block(limit, piece, FinishMode::Any)?;
        let produced = dec.dic_pos() - dic_pos;

        if produced != 0 {
            let start = self.st_wr;
            let end = dec.dic_pos();
            let offset = self.cursor_out;
            #[cfg(feature = "crc")]
            if !self.plan.is_none() {
                // A run the chase decoder takes over several steps must still
                // be cut only where the split points say, so the segmenter is
                // carried across steps and restarted only when the chase path
                // resumes somewhere else.
                if self.st_seg.as_ref().is_some_and(|s| s.pos() != offset) {
                    // Inlined `close_st_seg`: these are disjoint fields, and
                    // the decoder is borrowed across this block.
                    if let Some(seg) = self.st_seg.take() {
                        let checks = seg.finish();
                        if checks.len != 0 {
                            self.checks.push(checks);
                        }
                    }
                }
                let plan = self.plan.clone();
                self.st_seg
                    .get_or_insert_with(|| Segmenter::new(&plan, offset))
                    .update(dec.dic_slice(start, end));
            }
            if self.ordered && self.emitted_out != offset {
                // Blocks dispatched earlier have not landed yet, so this one
                // has to wait its turn in memory.
                let mut b = match self.spare_out.pop() {
                    Some(b) => {
                        self.spare_cap -= b.capacity() as u64;
                        b
                    }
                    None => Vec::new(),
                };
                b.clear();
                b.extend_from_slice(dec.dic_slice(start, end));
                let len = b.len();
                self.ready_cap += b.capacity() as u64;
                self.ready_bytes += len as u64;
                self.ready.insert(offset, (offset, DicBuf::Owned(b), len));
            } else {
                sink(offset, dec.dic_slice(start, end));
                self.emitted_out = offset + produced as u64;
                *left -= produced.min(*left);
            }
            dec.wrap_dic_pos();
            self.st_wr = dec.dic_pos();
        }

        self.chase_bytes += produced as u64;
        self.cursor_in += used as u64;
        self.cursor_out += produced as u64;
        self.retire_runs();
        self.note_end();
        self.mark_peak();

        if status == Status::FinishedWithMark {
            self.complete = true;
            self.stream_end = Some(self.cursor_in);
        }
        if used == 0 && produced == 0 {
            // The input ended without an end marker.
            if self.input_done && !self.complete {
                return Err(Error::Truncated);
            }
            return Ok(false);
        }
        self.release_input();
        Ok(true)
    }

    /// Drops the runs at the front of `pending` that end at or before the
    /// cursor: the single-threaded path has decoded them.
    fn drop_passed_runs(&mut self) {
        while let Some(front) = self.pending.front().copied() {
            if front.in_offset + front.packed_len <= self.cursor_in {
                self.st_retired_end = front.in_offset + front.packed_len;
                self.pending.pop_front();
                self.runs_claimed += 1;
                self.next_index += 1;
            } else {
                break;
            }
        }
    }

    /// Drops runs the single-threaded path has decoded past, and works out
    /// whether the cursor is at a boundary.
    fn retire_runs(&mut self) {
        self.drop_passed_runs();
        self.st_in_run = match self.pending.front() {
            Some(front) => self.cursor_in > front.in_offset,
            // Past every complete run: inside the run still arriving, at its
            // start, or exactly at the end marker. At its start - the end of
            // the run the chase has just finished - the chase is in no run,
            // and the next one is a worker's once it is complete; holding on
            // there would decode it here a step at a time, chasing off or
            // not.
            None => {
                let at_start = self.cursor_in == self.st_retired_end
                    && self.st.as_ref().is_none_or(Lzma2Decoder::at_chunk_boundary);
                !at_start && self.stream_end.is_none_or(|e| self.cursor_in + 1 < e)
            }
        };
    }

    /// Notices that the threaded path has claimed the last run there is.
    fn note_end(&mut self) {
        if let Some(end) = self.stream_end
            && self.pending.is_empty()
            && !self.st_in_run
            && self.cursor_in + 1 >= end
            // The cursor reaching the end marker is not the same as the bytes
            // before it being a whole stream: a chase decoder stopped in the
            // middle of a chunk - it ran out of the caller's output budget
            // before the chunk's declared size was produced - is at the end
            // marker with a chunk still owing output, and that stream is
            // truncated. Only the chase can be in that position; a worker
            // either decodes its whole run or fails it.
            && self.st.as_ref().is_none_or(Lzma2Decoder::at_chunk_boundary)
        {
            self.complete = true;
            self.cursor_in = end;
        }
    }
}

#[cfg(test)]
mod tests {
    //! The admission and dispatch rules, driven by hand.
    //!
    //! These call `scan` and `dispatch` directly and never `collect` unless the
    //! test says so, so the runs out with workers and the input they pin stay
    //! exactly where the test put them whatever the workers get on with: a
    //! worker hands its claim back inside the block it finishes, and nothing
    //! here takes that block in until it is asked to.

    use super::*;

    const MIB: usize = 1 << 20;

    #[test]
    fn a_single_run_chase_keeps_only_its_own_input_spares() {
        let stream = run(4 * MIB, 7);
        let mut d = decoder(16, u64::MAX);
        for piece in stream.chunks(MIB / 4) {
            hold(&mut d, piece);
        }
        let mut decoded = Vec::new();
        d.drain_upto(2 * MIB, |_, bytes| decoded.extend_from_slice(bytes))
            .unwrap();
        assert_eq!(decoded.len(), 2 * MIB);
        assert!(d.st_in_run);
        assert_eq!(d.outstanding, 0);
        assert!(
            d.segs.spare_bytes() <= (MIB / 2) as u64,
            "a chase needs one input piece and one refill, not sixteen slots: {}",
            d.segs.spare_bytes()
        );
        d.feed(&[0]).unwrap();
        d.end_of_input();
        d.drain(|_, bytes| decoded.extend_from_slice(bytes))
            .unwrap();
        assert_eq!(decoded.len(), 4 * MIB);
        for (i, byte) in decoded.into_iter().enumerate() {
            assert_eq!(byte, (i as u8).wrapping_add(7));
        }
    }

    /// Given no limit, a 32-bit target keeps its runs in flight under
    /// 1 GiB, set at the start or later. A caller's limit is the caller's.
    #[test]
    fn with_no_limit_a_32_bit_target_works_to_one_gib() {
        let unlimited = if usize::BITS == 64 { u64::MAX } else { 1 << 30 };
        let options = |memory_limit| Lzma2MtOptions {
            threads: 8,
            memory_limit,
        };
        let mut d = Lzma2AdaptiveDecoder::new(26, &options(u64::MAX)).unwrap();
        assert_eq!(d.memory_limit, unlimited);
        d.set_memory_limit(3 << 30);
        assert_eq!(d.memory_limit, 3 << 30);
        d.set_memory_limit(u64::MAX);
        assert_eq!(d.memory_limit, unlimited);
        let d = Lzma2AdaptiveDecoder::new(26, &options(3 << 30)).unwrap();
        assert_eq!(d.memory_limit, 3 << 30);
    }

    /// A run longer than a 32-bit `usize` is chased, as one over the memory
    /// limit is, rather than failing the decode.
    #[cfg(target_pointer_width = "32")]
    #[test]
    fn a_run_past_the_address_space_is_chased() {
        let mut packed = run(2 * MIB, 1);
        packed.extend_from_slice(&run(2 * MIB, 2));
        packed.push(0);
        let mut d = decoder(2, u64::MAX);
        hold(&mut d, &packed);
        d.scan().unwrap();
        d.pending.front_mut().unwrap().unpacked_len = 1 << 32;
        assert_eq!(d.dispatch().unwrap(), Dispatch::Chase);
    }

    #[test]
    fn a_complete_lone_run_streams_without_a_whole_run_output() {
        let mut packed = run(4 * MIB + 17, 7);
        packed.push(0);
        for threads in [2, 16] {
            for ordered in [false, true] {
                let mut d = decoder(threads, u64::MAX);
                d.set_chase(false);
                d.set_ordered(ordered);
                for piece in packed.chunks(MIB / 4) {
                    hold(&mut d, piece);
                }
                d.scan().unwrap();
                assert_eq!(d.dispatch().unwrap(), Dispatch::Chase);
                let mut decoded = Vec::new();
                while !d.complete {
                    let before = decoded.len();
                    d.drain_upto(37_019, |offset, bytes| {
                        assert_eq!(offset, decoded.len() as u64);
                        decoded.extend_from_slice(bytes);
                    })
                    .unwrap();
                    assert!(decoded.len() > before || d.complete);
                    assert!(d.pool.is_none());
                    assert_eq!(d.ready_cap, 0);
                    assert_eq!(d.outstanding_bytes, 0);
                }
                assert_eq!(decoded.len(), 4 * MIB + 17);
                assert!(
                    decoded
                        .iter()
                        .enumerate()
                        .all(|(i, &byte)| byte == (i as u8).wrapping_add(7))
                );
            }
        }

        // A complete short run still uses less memory than the dictionary.
        let mut short = run(MIB / 2, 3);
        short.push(0);
        let mut d = decoder(2, u64::MAX);
        hold(&mut d, &short);
        d.scan().unwrap();
        assert_eq!(d.dispatch().unwrap(), Dispatch::Sent);

        // A second run preserves real parallel work even when both are here.
        let mut multiple = run(2 * MIB, 1);
        multiple.extend_from_slice(&run(2 * MIB, 2));
        multiple.push(0);
        let mut d = decoder(2, u64::MAX);
        hold(&mut d, &multiple);
        d.scan().unwrap();
        assert_eq!(d.dispatch().unwrap(), Dispatch::Sent);
        assert_eq!(d.dispatch().unwrap(), Dispatch::Sent);
    }

    #[test]
    #[cfg(feature = "enc")]
    fn a_complete_lone_compressed_run_preserves_bytes_and_split_checksums() {
        use crate::mt::checksum::Checksum;
        let plain: Vec<u8> = (0..MIB + 31).map(|i| ((i * 29) ^ (i >> 7)) as u8).collect();
        let props = crate::LzmaEncProps {
            level: 1,
            dict_size: 1 << 16,
            num_threads: 1,
            ..Default::default()
        };
        let (prop, packed) = crate::encode_lzma2(&plain, &props).unwrap();
        let mut d = Lzma2AdaptiveDecoder::new(
            prop,
            &Lzma2MtOptions {
                threads: 4,
                memory_limit: u64::MAX,
            },
        )
        .unwrap();
        d.set_chase(false);
        d.set_checksum(&ChecksumPlan::new(Checksum::Crc32).with_split_points([17, 65_539]));
        hold(&mut d, &packed);
        d.scan().unwrap();
        assert_eq!(d.pending.len(), 1);
        assert_eq!(d.dispatch().unwrap(), Dispatch::Chase);
        let mut decoded = Vec::new();
        while !d.complete {
            let before = decoded.len();
            d.drain_upto(4_093, |offset, bytes| {
                assert_eq!(offset, decoded.len() as u64);
                decoded.extend_from_slice(bytes);
            })
            .unwrap();
            assert!(decoded.len() > before || d.complete);
        }
        assert_eq!(decoded, plain);
        assert!(d.pool.is_none());
        let checks = d.take_checks();
        let segments: Vec<_> = checks.iter().flat_map(|block| &block.segments).collect();
        assert_eq!(segments.len(), 3);
        let mut offset = 0;
        for segment in segments {
            assert_eq!(segment.offset, offset);
            let end = (offset + segment.len) as usize;
            assert_eq!(
                segment.check.crc32(),
                Some(crate::crc::crc32(&plain[offset as usize..end]))
            );
            offset += segment.len;
        }
        assert_eq!(offset, plain.len() as u64);
    }

    #[test]
    #[cfg(feature = "enc")]
    fn a_complete_lone_corrupt_run_keeps_the_worker_error_location() {
        let plain = vec![7; MIB + 31];
        let props = crate::LzmaEncProps {
            level: 1,
            dict_size: 1 << 16,
            num_threads: 1,
            ..Default::default()
        };
        let (prop, mut packed) = crate::encode_lzma2(&plain, &props).unwrap();
        assert!(
            packed[0] >= 0xe0,
            "first chunk resets properties and dictionary"
        );
        assert_eq!(packed[6], 0, "range coder initialization byte");
        packed[6] = 1;
        for lone in [true, false] {
            let mut stream = packed.clone();
            if !lone {
                assert_eq!(stream.pop(), Some(0));
                stream.extend_from_slice(&run(4096, 3));
                stream.push(0);
            }
            let mut d = Lzma2AdaptiveDecoder::new(
                prop,
                &Lzma2MtOptions {
                    threads: 2,
                    memory_limit: u64::MAX,
                },
            )
            .unwrap();
            d.set_chase(false);
            hold(&mut d, &stream);
            d.end_of_input();
            let error = loop {
                match d.drain_upto(4093, |_, _| {}) {
                    Err(error) => break error,
                    Ok(_) => assert!(!d.complete, "corrupt range coder must fail"),
                }
            };
            assert_eq!(
                error,
                Error::CorruptRun {
                    index: 0,
                    out_offset: 0
                }
            );
            assert_eq!(d.st_lone_run, lone);
        }
    }

    #[test]
    fn a_completed_wave_recycles_its_buffers_inside_the_pair_bound() {
        let mut stream = run(MIB, 1);
        stream.extend_from_slice(&run(MIB, 2));
        stream.extend_from_slice(&run(MIB, 3));
        stream.push(0);
        let mut d = decoder(2, 8 * MIB as u64);
        for piece in stream.chunks(MIB / 4).take(9) {
            hold(&mut d, piece);
        }
        d.scan().unwrap();
        for _ in 0..2 {
            assert_eq!(d.dispatch().unwrap(), Dispatch::Sent);
        }
        while d.outstanding > 0 {
            assert!(d.collect(true));
        }
        assert!(d.holding() <= d.limit());
        let mut returned = 0;
        while let Some(piece) = d.reclaim_piece() {
            returned += piece.capacity();
        }
        assert_eq!(
            returned,
            2 * MIB,
            "all eight finished input pieces are reusable"
        );
        let mut left = usize::MAX;
        let mut decoded = Vec::new();
        d.emit(&mut |_, bytes| decoded.extend_from_slice(bytes), &mut left);
        assert_eq!(decoded.len(), 2 * MIB);
        assert_eq!(d.spare_out.len(), 2, "both workers keep their output");
        assert_eq!(d.growth(MIB as u64), 0);
        assert!(d.holding() <= d.limit());
        for (i, byte) in decoded.into_iter().enumerate() {
            assert_eq!(byte, (i as u8).wrapping_add(if i < MIB { 1 } else { 2 }));
        }
    }

    #[test]
    fn held_bytes_leave_out_what_is_parked() {
        let mut stream = run(MIB, 1);
        stream.extend_from_slice(&run(MIB, 2));
        stream.push(0);
        let mut d = decoder(2, 8 * MIB as u64);
        for piece in stream.chunks(MIB / 4) {
            hold(&mut d, piece);
        }
        d.end_of_input();
        d.scan().unwrap();
        for _ in 0..2 {
            assert_eq!(d.dispatch().unwrap(), Dispatch::Sent);
        }
        while d.outstanding > 0 {
            assert!(d.collect(true));
        }
        let mut left = usize::MAX;
        let mut decoded = 0;
        d.emit(&mut |_, bytes| decoded += bytes.len(), &mut left);
        assert_eq!(decoded, 2 * MIB);
        // Both outputs are parked for the next dispatch and the input pieces
        // they came from wait to be reclaimed: nothing is in flight.
        assert_eq!(d.spare_out.len(), 2);
        let parked = d.spare_cap + d.segs.spare_bytes();
        assert!(parked >= 2 * MIB as u64);
        assert_eq!(d.parked_bytes(), parked);
        assert_eq!(d.held_bytes(), d.segs.held_bytes() - d.segs.spare_bytes());
        assert_eq!(d.held_bytes() + d.parked_bytes(), d.holding());
        assert!(d.held_bytes() < MIB as u64, "{}", d.held_bytes());
        let ledger = d.ledger();
        assert_eq!(
            ledger.input_bytes + ledger.runs_out_bytes + ledger.runs_waiting_bytes,
            d.held_bytes()
        );
        assert_eq!(ledger.parked_bytes, d.parked_bytes());
        // A dispatch into a parked buffer adds that buffer to what is held,
        // and nothing to what the limit governs.
        assert_eq!(d.dispatch_cost(MIB as u64), MIB as u64);
        assert_eq!(d.growth(MIB as u64), 0);
        // A limit lowered to what is in flight is met by giving parked
        // capacity back, not by holding work over it.
        let in_flight = d.held_bytes();
        d.set_memory_limit(in_flight);
        assert_eq!(d.parked_bytes(), 0);
        assert_eq!(d.held_bytes(), in_flight);
        assert!(d.holding() <= in_flight);
    }

    /// Resetting the limit to none sheds parked buffers against what none
    /// means on the target: nothing on 64-bit, 1 GiB on 32-bit.
    #[test]
    fn no_limit_sheds_parked_buffers_against_the_target_default() {
        let mut stream = run(MIB, 1);
        stream.extend_from_slice(&run(MIB, 2));
        stream.push(0);
        let mut d = decoder(2, 8 * MIB as u64);
        for piece in stream.chunks(MIB / 4) {
            hold(&mut d, piece);
        }
        d.end_of_input();
        d.scan().unwrap();
        for _ in 0..2 {
            assert_eq!(d.dispatch().unwrap(), Dispatch::Sent);
        }
        while d.outstanding > 0 {
            assert!(d.collect(true));
        }
        let mut left = usize::MAX;
        d.emit(&mut |_, _| {}, &mut left);
        let parked = d.parked_bytes();
        assert!(parked >= 2 * MIB as u64);

        // Under no limit what is parked stays where it fits.
        d.set_memory_limit(u64::MAX);
        assert_eq!(d.parked_bytes(), parked);

        // Work held past 1 GiB leaves no room on a 32-bit target.
        d.outstanding_bytes = 1 << 30;
        d.set_memory_limit(u64::MAX);
        if usize::BITS < 64 {
            assert_eq!(d.parked_bytes(), 0);
        } else {
            assert_eq!(d.parked_bytes(), parked);
        }
        d.outstanding_bytes = 0;

        // A lower limit sheds on either target.
        let in_flight = d.held_bytes();
        d.set_memory_limit(in_flight);
        assert_eq!(d.parked_bytes(), 0);
    }

    /// A run of LZMA2 stored chunks unpacking to `len` bytes: `0x01` for the
    /// first chunk, `0x02` after, at most 64 KiB a chunk.
    fn run(len: usize, seed: u8) -> Vec<u8> {
        let mut packed = Vec::new();
        let mut left = len;
        let mut first = true;
        while left > 0 {
            let n = left.min(1 << 16);
            packed.push(if first { 0x01 } else { 0x02 });
            let size = u16::try_from(n - 1).expect("at most 64 KiB");
            packed.extend_from_slice(&size.to_be_bytes());
            packed.extend((0..n).map(|i| seed.wrapping_add(i as u8)));
            first = false;
            left -= n;
        }
        packed
    }

    fn decoder(threads: usize, limit: u64) -> Lzma2AdaptiveDecoder {
        Lzma2AdaptiveDecoder::new(
            16,
            &Lzma2MtOptions {
                threads,
                memory_limit: limit,
            },
        )
        .expect("props")
    }

    /// A run the calling thread decodes while an earlier one is out fails
    /// after that one's output, not before it.
    #[test]
    fn a_chased_run_fails_after_the_runs_before_it() {
        let first = run(1000, 7);
        let mut stream = first.clone();
        // An LZMA chunk of 6,000 bytes from 10 that start no range coder.
        stream.extend_from_slice(&[0xE0, 0x17, 0x6F, 0x00, 0x09, 93]);
        stream.extend_from_slice(&[0xFF; 10]);
        stream.push(0);

        let mut d = decoder(2, 4000);
        hold(&mut d, &stream);
        d.end_of_input();
        d.scan().expect("scan");
        assert!(matches!(d.dispatch(), Ok(Dispatch::Sent)));
        assert!(matches!(d.dispatch(), Ok(Dispatch::Chase)));
        // The first run has not been taken in, whatever its worker has done.
        let mut early = 0;
        let step = d.chase_step(&mut |_, b: &[u8]| early += b.len(), &mut usize::MAX.clone());
        assert_eq!((step, early), (Ok(true), 0));

        let mut out = Vec::new();
        let res = d.drain(|off, b| {
            assert_eq!(off, out.len() as u64);
            out.extend_from_slice(b);
        });
        assert_eq!(res, Err(Error::CorruptData));
        assert_eq!(out, first[3..]);
    }

    /// Exactly `bytes`, in an allocation exactly that large, so what the
    /// queue charges for it is what the test reckons with.
    fn exact(bytes: &[u8]) -> Vec<u8> {
        bytes.to_vec().into_boxed_slice().into_vec()
    }

    /// Puts a piece in the queue without asking the admission rule: the
    /// state a test starts from, not the thing it tests.
    fn hold(d: &mut Lzma2AdaptiveDecoder, bytes: &[u8]) {
        d.segs.push_owned(exact(bytes));
    }

    #[test]
    fn read_ahead_sizes_larger_pending_runs_without_reserving_their_output() {
        let mut d = decoder(1, u64::MAX);
        hold(&mut d, &run(1 << 15, 0));
        hold(&mut d, &run(2 * MIB, 1));
        hold(&mut d, &[1]);
        d.scan().unwrap();
        assert_eq!(d.pending.len(), 2);
        let base = d.pair_bytes();
        let pair = d.run_pair();
        d.set_read_ahead(2);
        assert_eq!(d.pair_bytes() - base, d.pending[1].packed_len);
        assert_eq!(d.run_pair(), pair, "active output reservation is unchanged");
        d.pending[1].unpacked_len *= 10;
        assert_eq!(d.pair_bytes() - base, d.pending[1].packed_len);
    }

    #[test]
    fn read_ahead_completes_a_larger_open_run_with_workers_out() {
        for limit in [u64::MAX, 512 * 1024] {
            let mut d = decoder(2, limit);
            d.set_read_ahead(3);
            let small = run(1 << 15, 0);
            hold(&mut d, &small);
            hold(&mut d, &small);
            let mut large = run(2 * MIB, 1);
            // A following run declares the large one complete, but must not
            // expand the allowance for a fourth slot.
            large.extend_from_slice(&run(2 * MIB, 2));
            large.push(0);
            hold(&mut d, &large[..3]);
            d.scan().unwrap();
            for _ in 0..2 {
                assert_eq!(d.dispatch().unwrap(), Dispatch::Sent);
            }
            let mut pos = 3;
            let mut refused = false;
            while d.pending.is_empty() {
                let end = (pos + (1 << 15)).min(large.len());
                let take = d.feed(&large[pos..end]).unwrap();
                if take == 0 {
                    refused = true;
                    break;
                }
                pos += take;
                d.scan().unwrap();
                assert!(d.holding() <= d.memory_limit());
                assert!(d.memory_limit() <= limit);
            }
            // Completions stay uncollected, independently of worker timing.
            assert_eq!(d.outstanding, 2);
            if limit != u64::MAX {
                assert!(refused, "the caller's hard cap still stops read-ahead");
            } else {
                assert!(
                    !refused,
                    "small active runs must not strand larger read-ahead"
                );
                assert_eq!(d.pending.len(), 1);
                let bound = d.pair_bound();
                // Scanning farther into a fourth run cannot grow the extra slot.
                let end = (pos + (1 << 15)).min(large.len());
                hold(&mut d, &large[pos..end]);
                pos = end;
                d.scan().unwrap();
                assert_eq!(d.pair_bound(), bound);
            }
            // Widen after seeing the backlog, then prove that either budget
            // state still delivers every byte, including the partial run.
            d.set_threads(3);
            let mut decoded = alloc::vec![0; (1 << 16) + 4 * MIB];
            let mut emitted = 0;
            let mut finished = false;
            for _ in 0..10_000 {
                let end = (pos + (1 << 15)).min(large.len());
                pos += d.feed(&large[pos..end]).unwrap();
                if pos == large.len() {
                    d.end_of_input();
                }
                let status = d
                    .drain(|offset, bytes| {
                        let start = offset as usize;
                        decoded[start..start + bytes.len()].copy_from_slice(bytes);
                        emitted += bytes.len();
                    })
                    .unwrap();
                if status == DrainStatus::Finished {
                    finished = true;
                    break;
                }
                d.wait_for_worker();
            }
            assert!(finished, "decode must converge after read-ahead");
            assert_eq!(emitted, decoded.len());
            let expected: Vec<u8> = [(1 << 15, 0u8), (1 << 15, 0), (2 * MIB, 1), (2 * MIB, 2)]
                .into_iter()
                .flat_map(|(len, seed)| (0..len).map(move |i| seed.wrapping_add(i as u8)))
                .collect();
            assert_eq!(decoded, expected);
        }
    }

    #[test]
    fn read_ahead_cannot_block_an_idle_slot_or_create_a_fifth_busy_slot() {
        let mut d = decoder(3, u64::MAX);
        d.set_read_ahead(6);
        for i in 0..6 {
            hold(&mut d, &run(MIB, i));
        }
        hold(&mut d, &[1]); // Declare the sixth run without completing the seventh.
        d.scan().expect("scan");
        for _ in 0..3 {
            assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        }
        // Do not collect completions: outstanding accounting stays fixed
        // regardless of the workers' speed. No sleep or scheduling assumption.
        d.set_threads(4);
        d.set_read_ahead(4);
        assert!(d.holding() + d.growth(MIB as u64) > d.limit());
        let after = d.holding() + d.growth(MIB as u64);
        d.set_memory_limit(after - 1);
        assert!(!d.room_for(*d.pending.front().unwrap()));
        assert!(d.memory_limit() < after, "caller ceiling must win");
        d.set_memory_limit(u64::MAX);
        assert!(after <= d.memory_limit(), "report the permitted dispatch");
        assert_eq!(d.dispatch().expect("fourth dispatch"), Dispatch::Sent);
        assert!(d.holding() <= d.memory_limit(), "count retained input");
        assert_eq!(d.outstanding, 4);
        assert_eq!(d.dispatch().expect("fifth dispatch"), Dispatch::Busy);
        assert_eq!(d.runs_claimed(), 4);
    }

    #[test]
    fn a_piece_is_reckoned_against_the_idle_slots_only() {
        // Four threads, three runs out, the fourth run in hand and not yet
        // declared: the scanner has not seen where the next one starts.
        let mut d = decoder(4, 50 * MIB as u64);
        for i in 0..4 {
            hold(&mut d, &run(4 * MIB, i));
        }
        d.scan().expect("scan");
        assert_eq!(d.pending.len(), 3);
        for _ in 0..3 {
            assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        }
        assert_eq!(d.outstanding, 3);

        // The next piece starts at the boundary. The three runs out are
        // already charged where they sit, so the budget sets aside a run for
        // the one idle slot and no more, and that leaves room for the piece.
        let piece = exact(&run(4 * MIB, 4)[..2 * MIB]);
        let held = d.segs.held_bytes() - d.segs.spare_bytes();
        assert!(
            d.buf_budget() >= held + piece.len() as u64,
            "budget {} for {} held and a {} piece",
            d.buf_budget(),
            held,
            piece.len()
        );
        assert!(d.feed_owned(piece).expect("feed").is_none(), "refused");
        d.scan().expect("scan");
        assert_eq!(d.pending.len(), 1, "the fourth run is declared");
    }

    #[test]
    fn the_piece_that_completes_the_run_in_hand_is_taken() {
        // Eight threads under a caller's limit tighter than a pair each, four
        // runs out: the four slots without an output buffer have theirs set
        // aside, and what is left for input is the floor - the run in hand and
        // a header.
        let mut d = decoder(8, 50 * MIB as u64);
        for i in 0..4 {
            hold(&mut d, &run(4 * MIB, i));
        }
        let mut tail = run(4 * MIB, 4);
        tail.extend_from_slice(&run(4 * MIB, 5));
        // Three megabytes of the fifth run, which shows its header and so
        // declares the fourth.
        hold(&mut d, &tail[..3 * MIB]);
        d.scan().expect("scan");
        assert_eq!(d.pending.len(), 4);
        for _ in 0..4 {
            assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        }
        assert_eq!(d.outstanding, 4);

        // A whole 4 MiB piece: the megabyte or so that completes the fifth run
        // and three megabytes of the sixth. The floor leaves room for the run
        // and a megabyte beyond it, which is less than the piece, but the
        // limit has room for it.
        let piece = exact(&tail[3 * MIB..7 * MIB]);
        assert!(d.limit() < d.pair_bound());
        assert!(d.feed_owned(piece).expect("feed").is_none(), "refused");
        d.scan().expect("scan");
        assert_eq!(d.pending.len(), 1, "the fifth run is declared");
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        assert!(d.holding() <= d.limit());
    }

    #[test]
    fn a_short_last_piece_does_not_shrink_the_pair_bound() {
        // Three runs and the end marker, fed in whole pieces of the size the
        // caller reads in: the last piece is the few hundred bytes left over.
        let mut stream = run(4 * MIB, 0);
        stream.extend_from_slice(&run(4 * MIB, 1));
        stream.extend_from_slice(&run(4 * MIB, 2));
        stream.push(0);
        let tail = stream.len() % PIECE_TARGET;
        assert!(tail != 0 && (tail as u64) < MIN_BUF_BUDGET);

        let mut d = decoder(2, u64::MAX);
        let (whole, last) = stream.split_at(stream.len() - tail);
        for piece in whole.chunks(PIECE_TARGET) {
            hold(&mut d, piece);
        }
        d.scan().expect("scan");
        let bound = d.pair_bound();
        assert!(bound < u64::MAX);

        // The tail is the end of the stream, not the size of the pieces in
        // flight: the bound a pair per thread and its pieces make is the one
        // the whole pieces made. Were it to fall with the tail, a decoder
        // holding a pair per thread and its whole pieces would find itself
        // over its own limit with the last run in hand, and that run would
        // wait for a worker to land before it could go.
        hold(&mut d, last);
        d.scan().expect("scan");
        assert_eq!(d.pair_bound(), bound);
    }

    /// Decodes `stream` fed in one piece, checking after every drain that
    /// no more than the cap of runs waits in the decoder or its scanner.
    fn decode_counting_runs(stream: &[u8], threads: usize) -> (Vec<u8>, usize) {
        let mut d = decoder(threads, u64::MAX);
        let mut out = alloc::vec![0u8; 0];
        let mut fed = 0;
        let mut most = 0;
        loop {
            if fed < stream.len() {
                fed += d.feed(&stream[fed..]).expect("feed");
                if fed == stream.len() {
                    d.end_of_input();
                }
            }
            let status = d
                .drain(|off, b| {
                    let off = off as usize;
                    if out.len() < off + b.len() {
                        out.resize(off + b.len(), 0);
                    }
                    out[off..off + b.len()].copy_from_slice(b);
                })
                .expect("drain");
            assert!(d.pending.len() <= MAX_RUNS_AHEAD);
            assert!(d.scanner.pending_runs() <= MAX_RUNS_AHEAD);
            most = most.max(d.pending.len());
            if status == DrainStatus::Finished {
                return (out, most);
            }
        }
    }

    #[test]
    fn a_stream_of_tiny_runs_is_scanned_as_its_runs_are_taken() {
        // Four bytes of stream a run: a megabyte fed would be a quarter of a
        // million runs queued at once without the cap.
        let n = 3 * MAX_RUNS_AHEAD + 11;
        let mut stream = Vec::new();
        let mut plain = Vec::new();
        for i in 0..n {
            stream.extend_from_slice(&run(1, i as u8));
            plain.push(i as u8);
        }
        stream.push(0);
        for threads in [1, 4] {
            let (out, most) = decode_counting_runs(&stream, threads);
            assert_eq!(out, plain, "threads={threads}");
            assert!(most <= MAX_RUNS_AHEAD, "threads={threads}");
        }
    }

    #[test]
    fn a_chase_past_the_capped_scanner_drops_the_runs_it_decoded() {
        // One thread, so the chase decodes every run, a whole fed piece at a
        // step, and passes the scanner, which stops at the cap. The runs the
        // scanner then hands over are ones the chase has already decoded:
        // they must be dropped as they arrive, or they fill the queue, the
        // scan stops, and with no input left at the cursor nothing retires
        // them.
        let n = 100_000;
        let mut stream = Vec::new();
        let mut plain = Vec::new();
        for i in 0..n {
            stream.extend_from_slice(&run(1, i as u8));
            plain.push(i as u8);
        }
        stream.push(0);

        let mut d = decoder(1, 8 << 20);
        let mut out = alloc::vec![0u8; 0];
        let mut fed = 0;
        loop {
            let mut took = 0;
            if fed < stream.len() {
                let end = stream.len().min(fed + (64 << 10));
                took = d.feed(&stream[fed..end]).expect("feed");
                fed += took;
                if fed == stream.len() {
                    d.end_of_input();
                }
            }
            let status = d
                .drain(|off, b| {
                    let off = off as usize;
                    if out.len() < off + b.len() {
                        out.resize(off + b.len(), 0);
                    }
                    out[off..off + b.len()].copy_from_slice(b);
                })
                .expect("drain");
            assert!(d.pending.len() <= MAX_RUNS_AHEAD);
            if status == DrainStatus::Finished {
                break;
            }
            assert!(
                took != 0 || status == DrainStatus::Progress,
                "stalled after {} bytes out, {fed} fed",
                out.len()
            );
        }
        assert_eq!(out, plain);
    }

    #[test]
    fn a_stream_under_the_run_cap_decodes_the_same() {
        let mut stream = Vec::new();
        let mut plain = Vec::new();
        for i in 0..5 {
            let r = run(300_000, i);
            stream.extend_from_slice(&r);
            plain.extend((0..300_000).map(|j| i.wrapping_add(j as u8)));
        }
        stream.push(0);
        for threads in [1, 4] {
            let (out, _) = decode_counting_runs(&stream, threads);
            assert_eq!(out, plain, "threads={threads}");
        }
    }

    #[test]
    fn a_pair_per_thread_held_in_whole_pieces_fits_the_bound() {
        // Two threads, 1 MiB pieces, and runs that do not line up with them:
        // a small first run ends four bytes short of the first piece's end,
        // so the two 4 MiB runs after it are held in pieces reaching from
        // that first piece to one past their own end - a piece more than
        // their packed bytes come to.
        let mut stream = run(MIB - 52, 0);
        assert_eq!(stream.len(), MIB - 4);
        stream.extend_from_slice(&run(4 * MIB, 1));
        stream.extend_from_slice(&run(4 * MIB, 2));
        stream.extend_from_slice(&run(2 * MIB, 3));
        stream.push(0);

        let mut d = decoder(2, u64::MAX);
        for piece in stream[..10 * MIB].chunks(MIB) {
            hold(&mut d, piece);
        }
        d.scan().expect("scan");
        assert_eq!(d.pending.len(), 3);

        // The small run goes, lands and is handed over; the first piece stays,
        // because the next run starts in it.
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        assert!(d.collect(true));
        let mut left = usize::MAX;
        d.emit(&mut |_, _: &[u8]| {}, &mut left);
        // Ten pieces: their bytes and the bookkeeping each one costs.
        assert_eq!(
            d.segs.held_bytes() - d.segs.spare_bytes(),
            10 * (MIB as u64 + PIECE_OVERHEAD)
        );

        // Each thread takes one of the 4 MiB runs. That is a pair per thread,
        // which is what the bound is for, and it must not be refused for the
        // pieces the pairs are held in.
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        assert!(d.holding() <= d.limit());
    }

    #[test]
    fn a_read_handoff_keeps_one_spare_but_never_crosses_the_callers_limit() {
        const PIECE: usize = MIN_PIECE as usize;
        let mut d = decoder(2, u64::MAX);
        d.last_packed = (4 * PIECE) as u64;
        d.last_unpacked = (4 * PIECE) as u64;
        d.segs.set_park_budget((20 * PIECE) as u64, 20);
        for _ in 0..20 {
            d.segs.push_owned(alloc::vec![0; PIECE]);
        }
        d.segs.retain_from(d.segs.end());
        assert_eq!(d.segs.spare_bytes(), (20 * PIECE) as u64);
        // A parked piece is held at its bytes, its bookkeeping gone with the
        // run it carried, while the working bound allows for bookkeeping; so
        // what is kept is the whole pieces that fit under each line.
        let unit = PIECE as u64;
        let working_bound = d.limit();
        d.fit_parked_input();
        let kept = (working_bound + PIECE as u64) / unit * unit;
        assert_eq!(d.holding(), kept);
        let reused = d.reclaim_piece().expect("the next read has storage");
        assert_eq!(reused.capacity(), PIECE);
        assert_eq!(d.holding(), kept - unit);
        assert!(d.holding() <= working_bound);

        // An explicit ceiling never receives the handoff allowance.
        d.set_memory_limit(working_bound - PIECE as u64);
        d.fit_parked_input();
        assert_eq!(d.holding(), (working_bound - PIECE as u64) / unit * unit);
        assert!(d.holding() <= d.memory_limit());
    }

    #[test]
    fn surplus_output_is_dropped_when_the_thread_ceiling_shrinks() {
        for run_size in [MIB / 16, MIB, 4 * MIB] {
            let mut stream = run(run_size, 0);
            for i in 1..3 {
                stream.extend_from_slice(&run(run_size, i));
            }
            stream.push(0);
            let mut d = decoder(3, u64::MAX);
            hold(&mut d, &stream);
            d.scan().expect("scan");
            assert_eq!(d.pending.len(), 3);

            // Three occupied slots become surplus when the ceiling narrows.
            assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
            assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
            assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
            while d.outstanding > 0 {
                assert!(d.collect(true));
            }
            d.set_threads(2);
            assert_eq!((d.outstanding, d.ready.len()), (0, 3));

            // Two outputs still occupy the two permitted slots. The first
            // returned buffer must be released rather than parked as a third.
            let mut left = run_size;
            d.emit(&mut |_, _: &[u8]| {}, &mut left);
            assert_eq!(d.ready.len(), 2);
            assert!(d.spare_out.is_empty(), "{} parked", d.spare_out.len());

            // Delivering the second now frees one permitted slot for reuse.
            let mut left = run_size;
            d.emit(&mut |_, _: &[u8]| {}, &mut left);
            assert_eq!(d.spare_out.len(), 1);
        }
    }

    #[test]
    fn a_slot_is_reused_only_after_its_output_is_fully_delivered() {
        let mut stream = run(MIB, 0);
        for i in 1..4 {
            stream.extend_from_slice(&run(MIB, i));
        }
        stream.push(0);
        let mut d = decoder(2, u64::MAX);
        hold(&mut d, &stream);
        d.scan().unwrap();
        assert_eq!(d.dispatch().unwrap(), Dispatch::Sent);
        assert_eq!(d.dispatch().unwrap(), Dispatch::Sent);
        while d.outstanding > 0 {
            assert!(d.collect(true));
        }
        assert_eq!(d.dispatch().unwrap(), Dispatch::Busy);
        let original = d.ready.first_key_value().unwrap().1.1.as_ptr();

        let mut left = MIB / 2;
        d.emit(&mut |_, _: &[u8]| {}, &mut left);
        assert!(d.part.is_some());
        assert_eq!(d.dispatch().unwrap(), Dispatch::Busy);
        assert!(d.spare_out.is_empty());

        let mut left = MIB / 2;
        d.emit(&mut |_, _: &[u8]| {}, &mut left);
        assert_eq!(d.spare_out.len(), 1, "the pending run can use this now");
        assert!(d.holding() <= d.limit());
        assert_eq!(d.dispatch().unwrap(), Dispatch::Sent);
        assert!(d.spare_out.is_empty());
        while d.outstanding > 0 {
            assert!(d.collect(true));
        }
        assert_eq!(d.ready.get(&(2 * MIB as u64)).unwrap().1.as_ptr(), original);
        assert_eq!(d.dispatch().unwrap(), Dispatch::Busy);
        assert!(d.holding() <= d.limit());
    }

    #[test]
    fn the_ledger_splits_what_is_held_and_counts_each_refusal_once() {
        let mut stream = run(4 * MIB, 0);
        stream.extend_from_slice(&run(4 * MIB, 1));
        stream.extend_from_slice(&run(4 * MIB, 2));
        stream.push(0);
        let mut d = decoder(2, u64::MAX);
        hold(&mut d, &stream);
        d.scan().expect("scan");

        let sums = |d: &Lzma2AdaptiveDecoder| {
            let l = d.ledger();
            assert_eq!(
                l.input_bytes + l.runs_out_bytes + l.runs_waiting_bytes + l.parked_bytes,
                d.holding()
            );
            assert!(l.peak_held_bytes >= d.holding());
            l
        };
        let l = sums(&d);
        assert_eq!(l.input_bytes, stream.len() as u64 + PIECE_OVERHEAD);
        assert_eq!((l.runs_out, l.runs_waiting), (0, 0));

        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        let l = sums(&d);
        assert_eq!(l.runs_out, 2);
        assert_eq!(l.runs_out_bytes, 8 * MIB as u64);
        assert!(l.runs_decoding <= 2);

        // Both threads busy: the third run is held back, and however often
        // the decoder looks at it, that is one refusal.
        for _ in 0..3 {
            assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Busy);
        }
        assert_eq!(d.ledger().refused_busy, 1);
        assert_eq!(d.ledger().refused_room, 0);

        // Landed and waiting to be handed over: out of the workers' hands,
        // and no longer decoding.
        while d.outstanding > 0 {
            assert!(d.collect(true));
        }
        let l = sums(&d);
        assert_eq!((l.runs_out, l.runs_decoding, l.runs_waiting), (0, 0, 2));
        assert_eq!(l.runs_waiting_bytes, 8 * MIB as u64);
        let peak = l.peak_held_bytes;

        // Handed over: the buffers are parked or gone, and the peak stays.
        let mut left = usize::MAX;
        d.emit(&mut |_, _: &[u8]| {}, &mut left);
        let l = sums(&d);
        assert_eq!((l.runs_waiting, l.runs_waiting_bytes), (0, 0));
        assert_eq!(l.peak_held_bytes, peak);
    }

    #[test]
    fn an_owned_piece_is_admitted_by_what_it_will_cost() {
        // A head of 2304 bytes cut from a 4 MiB read, still in the 4 MiB
        // allocation. Holding it costs the allocation, and a limit with room
        // for the bytes but not the allocation must refuse it.
        let stream = run(64 << 10, 0);
        let mut head = Vec::with_capacity(4 * MIB);
        head.extend_from_slice(&stream[..2304]);
        assert!(head.capacity() >= 4 * MIB);

        let mut d = decoder(2, MIB as u64);
        let back = d.feed_owned(head).expect("feed");
        assert!(
            back.is_some(),
            "a 4 MiB allocation taken under a 1 MiB limit"
        );
        assert!(d.holding() <= d.memory_limit());

        // The same bytes in an allocation their size are taken.
        let exact = exact(&stream[..2304]);
        assert!(d.feed_owned(exact).expect("feed").is_none());
        assert!(d.holding() <= d.memory_limit());
    }

    #[test]
    fn the_pair_bound_does_not_fall_under_a_large_run_out() {
        // A 12 MiB run, a 1 MiB run, and the start of a third the scanner has
        // not seen the end of. Two threads take the first two.
        let mut stream = run(12 * MIB, 0);
        stream.extend_from_slice(&run(MIB, 1));
        let third = run(4 * MIB, 2);
        stream.extend_from_slice(&third[..MIB]);
        let mut d = decoder(2, u64::MAX);
        for piece in stream.chunks(MIB) {
            hold(&mut d, piece);
        }
        d.scan().expect("scan");
        assert_eq!(d.pending.len(), 2);
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);

        // Nothing is waiting at the cursor, and the last run dispatched is the
        // small one. Reckoned from that alone, a pair per thread is far less
        // than the large run out already holds; the bound counts the runs out
        // at their own sizes, so the decoder is never over its own limit for
        // work it has already handed out.
        assert!(d.pending.is_empty());
        assert!(
            d.holding() <= d.limit(),
            "{} held over a limit of {}",
            d.holding(),
            d.limit()
        );
    }

    #[test]
    fn a_refused_reader_is_never_left_waiting_on_itself() {
        // Chase off, a 2 MiB limit, and a first run of 4 MiB fed in 512 KiB
        // pieces: the run is larger than the limit, and until its end is seen
        // nobody knows that. The decoder takes what the scan reserve allows
        // and then refuses the next piece, with nothing out and no complete
        // run to dispatch.
        let mut stream = run(4 * MIB, 0);
        stream.extend_from_slice(&run(1 << 16, 1));
        stream.push(0);
        let mut d = decoder(4, 2 * MIB as u64);
        d.set_chase(false);

        let mut out = 0usize;
        let mut pieces = stream.chunks(MIB / 2).peekable();
        let mut hand: Option<Vec<u8>> = None;
        loop {
            if hand.is_none() {
                hand = pieces.next().map(exact);
            }
            let refused = match hand.take() {
                Some(p) => {
                    hand = d.feed_owned(p).expect("feed");
                    hand.is_some()
                }
                None => {
                    d.end_of_input();
                    false
                }
            };
            let status = d.drain(|_, b| out += b.len()).expect("drain");
            if status == DrainStatus::Finished {
                break;
            }
            // Asking for more input it has just refused, with nothing out to
            // wait for, is a decoder waiting on its own caller forever. With
            // the input refused, the decode has to go on without it.
            assert!(
                !(refused && status == DrainStatus::NeedsMoreInput && d.outstanding == 0),
                "refused a piece and then asked for more, with nothing in flight"
            );
        }
        assert_eq!(out, 4 * MIB + (1 << 16));
    }

    #[test]
    fn parked_capacity_is_shed_before_a_run_is_refused() {
        let mut d = decoder(4, 100 * MIB as u64);
        for i in 0..3 {
            hold(&mut d, &run(4 * MIB, i));
        }
        // An 8 MiB run, a small one and the end marker, in one piece the size
        // of the 8 MiB run, so the input pieces before it are worth parking.
        let mut rest = run(8 * MIB, 3);
        rest.extend_from_slice(&run(1 << 16, 4));
        rest.push(0);
        hold(&mut d, &rest);
        d.scan().expect("scan");
        assert_eq!(d.pending.len(), 5);
        for _ in 0..3 {
            assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        }

        // Let the three runs land and hand them over, so their buffers are
        // parked for the next run and the input they were read from is parked
        // for the next piece.
        while d.outstanding > 0 {
            assert!(d.collect(true));
        }
        let mut left = usize::MAX;
        let mut got = 0usize;
        d.emit(&mut |_, b: &[u8]| got += b.len(), &mut left);
        assert_eq!(got, 12 * MIB);
        assert!(
            d.spare_out.len() >= 2,
            "{} output buffers",
            d.spare_out.len()
        );
        assert!(d.segs.spare_bytes() > 0);

        // A limit the 8 MiB run is refused under by less than the capacity
        // this dispatch will not reuse.
        let next = d.pending[0];
        let reuse = d.spare_out.last().map_or(0, |b| b.capacity() as u64);
        let need = next.unpacked_len - reuse;
        let unused = d.spare_cap - reuse + d.segs.spare_bytes();
        let over = MIB as u64;
        assert!(over < unused);
        let parked = d.spare_out.len();
        d.set_memory_limit(d.holding() + need - over);
        assert!(!d.room_for(next));

        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        // One buffer covers the deficit and one supplies this dispatch.
        // The remaining buffers must survive for the following runs.
        assert_eq!(d.spare_out.len(), parked - 2);
        assert_eq!(d.spare_cap, (parked - 2) as u64 * reuse);
        // The output buffer let go of covers the run, so parked input stays.
        assert!(d.segs.spare_bytes() > 0);
        assert!(d.holding() <= d.memory_limit);
    }

    #[test]
    fn a_lowered_limit_governs_the_next_dispatch() {
        let mut d = decoder(4, 100 * MIB as u64);
        let mut stream = run(4 * MIB, 0);
        stream.extend_from_slice(&run(4 * MIB, 1));
        stream.extend_from_slice(&run(4 * MIB, 2));
        stream.push(0);
        hold(&mut d, &stream);
        d.scan().expect("scan");
        assert_eq!(d.pending.len(), 3);
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);

        // Nothing parked: the run costs its whole buffer.
        let next = d.pending[0];
        assert!(d.spare_out.is_empty());
        assert_eq!(d.growth(next.unpacked_len), next.unpacked_len);

        // Mid-stream, the caller's own queue grows and it lowers the limit to
        // what is left: one byte short of the next run, then exactly enough.
        let cost = d.growth(next.unpacked_len);
        d.set_memory_limit(d.holding() + cost - 1);
        assert_eq!(d.memory_limit(), d.holding() + cost - 1);
        assert!(!d.room_for(next));
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Busy);
        d.set_memory_limit(d.holding() + cost);
        assert!(d.room_for(next));
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        assert!(d.holding() <= d.memory_limit());

        // A parked buffer is what the next dispatch reuses, and the cost is
        // what it does not cover - the arithmetic `room_for` refuses on.
        d.recycle(DicBuf::Owned(Vec::with_capacity(MIB)));
        let last = d.pending[0];
        let reuse = d.spare_out.last().expect("parked").capacity() as u64;
        let cost = d.growth(last.unpacked_len);
        assert_eq!(cost, last.unpacked_len - reuse);
        d.set_memory_limit(d.holding() + cost - 1);
        assert!(!d.room_for(last));
        d.set_memory_limit(d.holding() + cost);
        assert!(d.room_for(last));
        assert_eq!(d.growth(reuse / 2), 0);
    }

    /// Decodes a whole run on a worker and hands it over, leaving the piece
    /// it came in parked and the start of the next run in hand.
    fn one_run_through_a_worker(d: &mut Lzma2AdaptiveDecoder) -> u64 {
        let first = run(MIB, 0);
        let next = run(MIB, 1);
        let mut out = 0u64;
        assert!(d.feed_owned(exact(&first)).expect("feed").is_none());
        assert!(
            d.feed_owned(exact(&next[..MIB / 2]))
                .expect("feed")
                .is_none()
        );
        while d.runs_claimed() == 0 || d.outstanding != 0 || out < MIB as u64 {
            d.drain(|_, b| out += b.len() as u64).expect("drain");
            d.wait_for_worker();
        }
        out
    }

    #[test]
    fn parked_input_does_not_make_a_decoder_short_of_input_chase() {
        // A decoder with chasing off, the run at the cursor half fed, nothing
        // out: it waits for the rest of the run. The piece the last run came
        // in is parked for the next copy, and the limit is exactly what is
        // held. Without the parked piece there is a piece's room, so this is
        // a decoder short of input and not one at its limit.
        let mut d = decoder(2, u64::MAX);
        d.set_chase(false);
        assert_eq!(one_run_through_a_worker(&mut d), MIB as u64);
        assert!(d.segs.spare_bytes() > 0, "the first run's piece is parked");
        assert_eq!(d.outstanding, 0);
        assert_eq!(d.chase_decoded_bytes(), 0);

        d.set_memory_limit(d.holding());
        let status = d.drain(|_, _| {}).expect("drain");
        assert_eq!(status, DrainStatus::NeedsMoreInput);
        assert_eq!(
            d.chase_decoded_bytes(),
            0,
            "the calling thread decoded a run it was only waiting to be fed"
        );
    }

    #[test]
    fn a_piece_handed_over_does_not_take_held_past_the_limit_by_what_is_parked() {
        // The piece the last run came in is parked for the next copy, and the
        // limit has room for the next piece only if the parked one is not
        // counted. A piece handed over is not copied into the parked one, so
        // taking it and keeping the parked one would hold both.
        let mut d = decoder(2, u64::MAX);
        d.set_chase(false);
        assert_eq!(one_run_through_a_worker(&mut d), MIB as u64);
        let parked = d.segs.spare_bytes();
        assert!(parked > 0, "the first run's piece is parked");

        let next = run(MIB, 1);
        let piece = exact(&next[MIB / 2..]);
        let limit = d.holding() - parked + piece.capacity() as u64 + PIECE_OVERHEAD;
        d.set_memory_limit(limit);
        assert!(
            d.feed_owned(piece).expect("feed").is_none(),
            "{:?}",
            d.ledger()
        );
        assert!(
            d.holding() <= d.memory_limit(),
            "held {} over the limit {}: {:?}",
            d.holding(),
            d.memory_limit(),
            d.ledger()
        );
    }

    #[test]
    fn a_piece_handed_over_with_runs_out_does_not_take_held_past_the_limit() {
        // The same with work in hand, which is the ordinary budget's path: a
        // run out on a worker, a piece parked, and a limit with room for the
        // next piece only beside the parked one's capacity.
        let mut d = decoder(2, u64::MAX);
        d.set_chase(false);
        assert_eq!(one_run_through_a_worker(&mut d), MIB as u64);
        let parked = d.segs.spare_bytes();
        assert!(parked > 0, "the first run's piece is parked");
        let next = run(MIB, 1);
        let third = run(MIB, 2);
        let mut rest = next[MIB / 2..].to_vec();
        rest.extend_from_slice(&third[..1]);
        assert!(d.feed_owned(exact(&rest)).expect("feed").is_none());
        d.scan().expect("scan");
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        assert!(d.has_work_in_hand());
        let parked = d.segs.spare_bytes();
        assert!(parked > 0, "a piece is parked: {:?}", d.ledger());

        let piece = exact(&third[1..third.len() / 2]);
        let limit = d.holding() - parked + piece.capacity() as u64 + PIECE_OVERHEAD;
        d.set_memory_limit(limit);
        assert_eq!(d.memory_limit(), limit, "the pair bound is not the limit");
        assert!(
            d.feed_owned(piece).expect("feed").is_none(),
            "{:?}",
            d.ledger()
        );
        assert!(
            d.holding() <= d.memory_limit(),
            "held {} over the limit {}: {:?}",
            d.holding(),
            d.memory_limit(),
            d.ledger()
        );
    }

    #[test]
    fn the_chase_lets_go_at_the_end_of_a_run() {
        // A run too large for the limit is chased; the next run has only
        // begun to arrive. Once the chase has finished the first run it is
        // between runs, not inside one, and the next run is the workers' as
        // soon as it is complete.
        let mut d = decoder(2, u64::MAX);
        d.set_chase(false);
        let first = run(256 << 10, 0);
        let next = run(256 << 10, 1);
        hold(&mut d, &first);
        hold(&mut d, &next[..next.len() / 2]);
        d.scan().expect("scan");
        assert_eq!(d.pending.len(), 1);

        d.set_memory_limit(1 << 10);
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Chase);
        let mut left = usize::MAX;
        while !d.pending.is_empty() {
            assert!(d.st_step(&mut |_, _| {}, &mut left).expect("step"));
        }
        assert_eq!(d.cursor_in, first.len() as u64);
        d.set_memory_limit(u64::MAX);

        assert!(!d.st_in_run, "at the boundary the chase is in no run");
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::None);
    }

    #[test]
    fn an_empty_owned_piece_after_cancel_is_refused_as_cancelled() {
        let mut d = decoder(2, u64::MAX);
        d.cancel();
        assert!(matches!(d.feed_owned(Vec::new()), Err(Error::Cancelled)));
        assert!(matches!(
            d.feed_shared(&Arc::new(Vec::new()), 0..0),
            Err(Error::Cancelled)
        ));
        assert!(matches!(d.feed(&[]), Err(Error::Cancelled)));
    }

    #[test]
    fn a_run_refused_for_a_cause_again_is_not_counted_again() {
        // One run, refused for want of a thread, then for want of room once
        // the caller lowers the limit, then for want of a thread again once
        // it raises it: two causes, each counted once.
        let mut d = decoder(2, u64::MAX);
        let mut stream = Vec::new();
        for i in 0..4 {
            stream.extend_from_slice(&run(MIB, i));
        }
        stream.push(0);
        hold(&mut d, &stream);
        d.scan().expect("scan");
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);

        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Busy);
        d.threads = 3;
        d.set_memory_limit(d.holding());
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Busy);
        d.threads = 2;
        d.set_memory_limit(u64::MAX);
        assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Busy);

        let l = d.ledger();
        assert_eq!(l.refused_busy, 1, "{l:?}");
        assert_eq!(l.refused_room, 1, "{l:?}");
    }

    #[test]
    fn the_next_runs_go_out_while_a_landed_run_waits_to_be_drained() {
        // 7-Zip's in-order thread holds its block until it has written it,
        // and the other threads read and decode the blocks after it in the
        // meantime: with four threads, three runs are taken in and decoded
        // while the first waits for the caller. The same here, under the pair
        // bound: nothing is drained, so the run that landed holds its pair,
        // and the fourth run is still admitted and dispatched.
        let mut d = decoder(4, u64::MAX);
        let runs: Vec<_> = (0..4).map(|i| run(4 * MIB, i)).collect();
        let mut stream = Vec::new();
        let mut cuts = Vec::new();
        for r in &runs {
            stream.extend_from_slice(r);
            cuts.push(stream.len() + 1);
        }
        stream.push(0);
        *cuts.last_mut().expect("four runs") = stream.len();
        let mut from = 0;
        let mut pieces = cuts.iter().map(|&to| {
            let p = exact(&stream[from..to]);
            from = to;
            p
        });

        for _ in 0..3 {
            let piece = pieces.next().expect("piece");
            assert!(d.feed_owned(piece).expect("feed").is_none());
            d.scan().expect("scan");
            assert_eq!(d.dispatch().expect("dispatch"), Dispatch::Sent);
        }
        // One of them lands and is not drained.
        assert!(d.collect(true));
        let l = d.ledger();
        assert!(l.runs_waiting >= 1, "{l:?}");

        let last = pieces.next().expect("piece");
        assert!(
            d.feed_owned(last).expect("feed").is_none(),
            "the fourth run's input refused while a landed run waits: {:?}",
            d.ledger()
        );
        d.scan().expect("scan");
        assert_eq!(
            d.dispatch().expect("dispatch"),
            Dispatch::Sent,
            "{:?}",
            d.ledger()
        );
        let l = d.ledger();
        assert_eq!(l.runs_out + l.runs_waiting, 4, "{l:?}");
        assert!(l.runs_waiting >= 1, "{l:?}");
        assert!(
            d.holding() <= d.pair_bound(),
            "held {} over the pair bound {}",
            d.holding(),
            d.pair_bound()
        );
    }

    #[test]
    fn a_finished_decoder_keeps_nothing_parked() {
        // Nothing can be fed to a finished decoder, so nothing it parked for
        // the next piece or the next run will ever be used.
        let mut d = decoder(2, u64::MAX);
        let mut stream = run(MIB, 0);
        stream.extend_from_slice(&run(MIB, 1));
        stream.push(0);
        let mut pos = 0;
        loop {
            if pos < stream.len() {
                let end = (pos + (256 << 10)).min(stream.len());
                pos += d.feed(&stream[pos..end]).expect("feed");
                if pos == stream.len() {
                    d.end_of_input();
                }
            }
            if d.drain(|_, _| {}).expect("drain") == DrainStatus::Finished {
                break;
            }
            d.wait_for_worker();
        }
        assert_eq!(d.holding(), 0, "{:?}", d.ledger());
    }

    /// Decodes `runs` runs of `run_len` bytes the way a budgeted reader
    /// does, and returns the runs claimed between each of its waits.
    ///
    /// The reader is sevenz-turbo's: chasing off, input read in `piece`
    /// sized reads and handed over whole, output drained a piece at a time,
    /// and a run's input read only once what the decoder holds leaves room
    /// under `limit` for the run's input and the output its dispatch adds.
    /// With nothing out to wait for it reads the next run regardless, since
    /// only its read can give the decoder work. It sleeps on the workers only when
    /// a drain delivered nothing and nothing could be read, and wakes when
    /// the runs out have landed.
    fn budgeted_waves(
        threads: usize,
        limit: u64,
        runs: u8,
        run_len: usize,
        piece: usize,
    ) -> Vec<u64> {
        // Each run is read with the header of the run after it, as the
        // reader declares a run it stops after: the decoder closes a run only
        // on the header that follows it.
        let mut stream = Vec::new();
        let mut starts = vec![0];
        for i in 0..runs {
            stream.extend_from_slice(&run(run_len, i));
            starts.push(stream.len() + 3);
        }
        let packed = (stream.len() / usize::from(runs)) as u64;
        stream.push(0);
        *starts.last_mut().expect("runs") = stream.len();
        let mut d = decoder(threads, limit);
        d.set_chase(false);
        let (mut fed, mut next_run) = (0, 0);
        let mut decoded = 0usize;
        let (mut waves, mut claimed_at_wait) = (Vec::new(), 0);
        let mut regardless = false;
        loop {
            let mut read = false;
            loop {
                if fed == stream.len() {
                    d.end_of_input();
                    break;
                }
                if fed == starts[next_run] {
                    // Until the decoder has scanned a run it has no pair
                    // bound, so the reader reserves an output for every run
                    // it has read as well as for this one.
                    let scanned = d.pending_runs() > 0 || d.runs_claimed() > 0;
                    let outputs = if scanned {
                        1
                    } else {
                        next_run as u64 - d.runs_claimed() + 1
                    };
                    let cost = d.dispatch_cost(run_len as u64 * outputs);
                    let room = d.held_bytes() + packed + cost <= limit;
                    if !room && !regardless {
                        break;
                    }
                    regardless = false;
                    next_run += 1;
                }
                let end = (fed + piece).min(starts[next_run]);
                if d.feed_owned(exact(&stream[fed..end]))
                    .expect("feed")
                    .is_some()
                {
                    break;
                }
                fed = end;
                read = true;
            }
            // A drain, a step at a time, so that the workers' runs land only
            // where the reader sleeps: runs this size take far longer to
            // decode than to read or hand over, and runs that went out
            // together land together.
            d.scan().expect("scan");
            loop {
                match d.dispatch().expect("dispatch") {
                    Dispatch::Sent => {}
                    Dispatch::Chase => panic!("a run chased: {:?}", d.ledger()),
                    Dispatch::Busy | Dispatch::None => break,
                }
            }
            let before = decoded;
            let mut left = piece;
            d.emit(
                &mut |offset, bytes: &[u8]| {
                    assert_eq!(offset, decoded as u64);
                    decoded += bytes.len();
                },
                &mut left,
            );
            assert!(
                d.held_bytes() + d.parked_bytes() <= limit,
                "{} held and {} parked over {limit}: {:?}",
                d.held_bytes(),
                d.parked_bytes(),
                d.ledger()
            );
            if d.complete && d.outstanding == 0 && d.ready.is_empty() && d.part.is_none() {
                break;
            }
            if decoded == before && !read {
                if d.outstanding == 0 {
                    // Nothing to wait for: only a read can give the decoder
                    // work, so the next run is read whatever the gate says.
                    assert!(!regardless, "stalled: {:?}", d.ledger());
                    regardless = true;
                    continue;
                }
                waves.push(d.runs_claimed() - claimed_at_wait);
                claimed_at_wait = d.runs_claimed();
                while d.outstanding > 0 {
                    assert!(d.collect(true));
                }
            }
        }
        assert_eq!(decoded, usize::from(runs) * run_len);
        assert_eq!(d.runs_claimed(), u64::from(runs));
        waves
    }

    #[test]
    fn a_limit_affording_two_runs_claims_them_two_at_a_time() {
        // sevenz-turbo's 553 MiB row at a quarter of a mebibyte to the
        // mebibyte: runs of 128 MiB unpacked from 112 MiB packed, read in
        // 4 MiB pieces under 545 MiB, room for two run pairs and not three.
        // Stored runs pack to their own size, so the limit keeps the ratio of
        // two and a quarter pairs. Parked capacity charged as held kept the
        // reader from reading the next run until both landed runs were
        // handed over and parked, and the waves went 2, 1, 2, 1, 2.
        let run_len = 4 * MIB;
        let limit = (run_len as u64 * 2) * 9 / 4;
        let waves: Vec<_> = [2, 4, 8]
            .into_iter()
            .map(|threads| {
                (
                    threads,
                    budgeted_waves(threads, limit, 8, run_len, 128 << 10),
                )
            })
            .collect();
        assert!(waves.iter().all(|(_, w)| w == &[2, 2, 2, 2]), "{waves:?}");
    }
}
