//! A pool of LZMA2 run decoders that outlives any one decode mode.
//!
//! C: nothing. [`super::mtdec`] is a faithful port of `C/MtDec.c`, in which
//! the threads *are* the control flow: they hand two event tokens around a
//! ring, thread 0 runs on the caller's stack, and the whole structure exists
//! for the duration of one blocking `Lzma2DecMt_Decode` call. That is a good
//! design for "decode this stream, return when done", and it is what the
//! throughput path uses.
//!
//! It cannot serve a caller that is chasing a download: such a caller feeds
//! bytes as they arrive, wants output back without blocking, and switches
//! between single- and multi-threaded decoding as the backlog of complete runs
//! grows and shrinks. So the adaptive decoder drives workers instead of being
//! driven by them, and this is the pool it drives: threads that are spawned on
//! first use, block on a channel when idle, decode whole runs handed to them,
//! and stay parked across a mode change rather than being torn down.
//!
//! The deviation is recorded in `docs/porting.md`.

use alloc::vec::Vec;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;

use crate::buffer::DicBuf;
use crate::error::{Error, FinishMode};
use crate::lzma2::Lzma2Decoder;
use crate::mt::segq::Seg;
use crate::mt::source::RunRead;

#[cfg(feature = "crc")]
use crate::mt::checksum::{BlockChecks, ChecksumPlan, Segmenter};

/// One independently decodable run, on its way to a worker.
pub(crate) struct Job {
    /// The run's index in the stream.
    pub(crate) index: u64,
    /// Where the run's output belongs.
    pub(crate) out_offset: u64,
    /// What the run's chunk headers say it decodes to.
    pub(crate) unpacked_len: usize,
    /// The run's compressed bytes, exactly: the next run's control byte is
    /// not included. They are references to the pieces of input the run spans,
    /// not a copy of them, so dispatching a run moves no bytes. Empty when
    /// the worker reads the run itself.
    pub(crate) packed: Vec<Seg>,
    /// Where the worker reads the run from, when it was not handed over.
    pub(crate) read: Option<RunRead>,
    /// A buffer to decode into, recycled from a previous block: owned, or a
    /// window lent for an earlier run.
    pub(crate) out: DicBuf,
    /// Where the worker gets a window for a run whose output is over the
    /// backing's in-RAM limit and that came with no window big enough.
    /// `None` when the output is in RAM.
    pub(crate) window: Option<crate::WindowBacking>,
    /// What the dispatcher charged its memory accounting for this job: the two
    /// buffers above, as they were when they left. Carried by the job and
    /// handed back untouched so that what comes off the running total is
    /// exactly what went on it.
    pub(crate) held: u64,
    /// What to checksum over the run, in this worker, before the block is
    /// handed back. See [`crate::checksum`].
    #[cfg(feature = "crc")]
    pub(crate) plan: ChecksumPlan,
}

/// A finished job on its way back.
pub(crate) struct Done {
    pub(crate) index: u64,
    pub(crate) out_offset: u64,
    pub(crate) unpacked_len: usize,
    /// The decoded block, or why it could not be decoded. Either way the
    /// buffer comes back so it can be used again.
    pub(crate) res: Result<(), Error>,
    pub(crate) out: DicBuf,
    /// The job's references to its input, returned so that the last of them
    /// is dropped where the queue can see it and give the memory back.
    pub(crate) packed: Vec<Seg>,
    /// The job's reader, returned for its buffer and for the source's own
    /// error when `res` is [`Error::Read`].
    pub(crate) read: Option<RunRead>,
    /// What the dispatcher charged for the job, echoed back unchanged.
    pub(crate) held: u64,
    /// The allocator's own error, when `res` is [`Error::WindowAlloc`].
    pub(crate) window_err: Option<crate::WindowAllocError>,
    /// What the worker checksummed, if the run decoded and a plan asked for
    /// it.
    #[cfg(feature = "crc")]
    pub(crate) checks: Option<BlockChecks>,
}

/// Worker threads shared by every decode mode.
pub(crate) struct Pool {
    dict_prop: u8,
    job_tx: Option<Sender<Job>>,
    done_rx: Receiver<Done>,
    done_tx: Sender<Done>,
    job_rx: Arc<std::sync::Mutex<Receiver<Job>>>,
    cancel: Arc<AtomicBool>,
    /// Workers that exist and have not yet returned. Raised with the handle
    /// and lowered by the worker on its way out, so a thread the OS has not
    /// scheduled yet still counts. Only a test reads it, but it is what makes
    /// "no thread is left behind" checkable rather than asserted.
    live: Arc<AtomicUsize>,
    /// Runs handed to a worker and not yet decoded: raised on dispatch and
    /// lowered by the worker as it hands the block back, so a block that is
    /// finished but not yet collected does not count.
    decoding: Arc<AtomicUsize>,
    handles: Vec<JoinHandle<()>>,
}

impl Pool {
    pub(crate) fn new(dict_prop: u8) -> Self {
        let (job_tx, job_rx) = channel::<Job>();
        let (done_tx, done_rx) = channel::<Done>();
        Pool {
            dict_prop,
            job_tx: Some(job_tx),
            done_rx,
            done_tx,
            job_rx: Arc::new(std::sync::Mutex::new(job_rx)),
            cancel: Arc::new(AtomicBool::new(false)),
            live: Arc::new(AtomicUsize::new(0)),
            decoding: Arc::new(AtomicUsize::new(0)),
            handles: Vec::new(),
        }
    }

    /// How many threads have actually been spawned.
    pub(crate) fn spawned(&self) -> usize {
        self.handles.len()
    }

    /// How many worker threads are running right now.
    ///
    /// Counted from the spawn, not from the thread's first instruction: a
    /// worker the OS has created but not yet scheduled is alive, and on a
    /// loaded machine that gap is wide enough to see.
    pub(crate) fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// How many runs a worker is decoding right now. A run whose block is
    /// finished and waiting to be collected is not one of them.
    pub(crate) fn decoding(&self) -> usize {
        self.decoding.load(Ordering::Relaxed)
    }

    /// Spawns one more worker, if the pool is still accepting work.
    ///
    /// Workers are added on demand: a decoder configured for sixteen threads
    /// that only ever has one run in flight never creates the other fifteen.
    pub(crate) fn grow(&mut self) {
        if self.job_tx.is_none() || self.cancel.load(Ordering::Relaxed) {
            return;
        }
        let rx = Arc::clone(&self.job_rx);
        let tx = self.done_tx.clone();
        let cancel = Arc::clone(&self.cancel);
        let live = Arc::clone(&self.live);
        let decoding = Arc::clone(&self.decoding);
        let prop = self.dict_prop;
        // Allocate probability tables together on the dispatching thread.
        // Per-worker allocation spreads these small, long-lived tables over
        // allocator arenas. Failure must not leave a handle with no decoder.
        let Ok(decoder) = Lzma2Decoder::new_probs_only(prop) else {
            return;
        };
        let name = alloc::format!("lzma2-mt-{}", self.handles.len());
        // Counted here rather than as the worker's first act: the count has to
        // rise with the handle it belongs to. A worker increments only once the
        // OS gets round to running it, which on a loaded machine can be long
        // after the spawn returns, and until then the pool would be reporting
        // fewer live workers than it holds handles for.
        self.live.fetch_add(1, Ordering::Relaxed);
        let spawned = std::thread::Builder::new().name(name).spawn(move || {
            worker(prop, decoder, &rx, &tx, &cancel, &decoding);
            live.fetch_sub(1, Ordering::Relaxed);
        });
        // A thread that will not start is not an error: the work is simply
        // done by the threads that did, or on the caller's own stack. Its
        // closure never runs, so the count comes back down here.
        match spawned {
            Ok(h) => self.handles.push(h),
            Err(_) => {
                self.live.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }

    /// Hands a run to whichever worker wakes first.
    pub(crate) fn dispatch(&self, job: Job) -> Result<(), Error> {
        match &self.job_tx {
            Some(tx) => tx.send(job).map_err(|_| Error::Cancelled),
            None => Err(Error::Cancelled),
        }
    }

    /// Takes a finished block if one is ready, without waiting.
    pub(crate) fn try_collect(&self) -> Option<Done> {
        self.done_rx.try_recv().ok()
    }

    /// Waits for the next finished block.
    ///
    /// Only ever called with work outstanding, but it still refuses to wait
    /// forever: the pool holds a sender of its own so the channel never
    /// disconnects, and a worker that has died would otherwise hang its
    /// dispatcher. If nothing arrives and no worker is alive to send it, the
    /// answer is "never".
    pub(crate) fn collect(&self) -> Option<Done> {
        loop {
            match self
                .done_rx
                .recv_timeout(core::time::Duration::from_millis(50))
            {
                Ok(d) => return Some(d),
                Err(RecvTimeoutError::Disconnected) => return None,
                Err(RecvTimeoutError::Timeout) => {
                    if self.handles.iter().all(JoinHandle::is_finished) {
                        return None;
                    }
                }
            }
        }
    }

    /// Stops the workers and waits for them.
    pub(crate) fn shutdown(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        // Dropping the sender is what wakes an idle worker: its `recv` fails.
        self.job_tx = None;
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A worker's whole life: park on the channel, decode one run, park again.
///
/// The decoder and its probability table are built once and reused; a run's
/// output buffer is its dictionary, so no worker ever allocates one.
fn worker(
    dict_prop: u8,
    mut dec: Lzma2Decoder,
    rx: &std::sync::Mutex<Receiver<Job>>,
    tx: &Sender<Done>,
    cancel: &AtomicBool,
    decoding: &AtomicUsize,
) {
    loop {
        // The lock is held only across `recv`, which is where a worker waits.
        // `Receiver` is not `Sync`, so the queue is shared this way rather
        // than cloned; contention is one hand-off per run.
        let mut job = {
            let g = match rx.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            match g.recv() {
                Ok(j) => j,
                Err(_) => return,
            }
        };

        if cancel.load(Ordering::Relaxed) {
            let _ = tx.send(Done {
                index: job.index,
                out_offset: job.out_offset,
                unpacked_len: job.unpacked_len,
                res: Err(Error::Cancelled),
                out: job.out,
                packed: job.packed,
                read: job.read,
                held: job.held,
                window_err: None,
                #[cfg(feature = "crc")]
                checks: None,
            });
            continue;
        }

        // Counted from here, where a worker has the run in hand, and not from
        // the dispatch: a job waiting on the channel is not being decoded.
        decoding.fetch_add(1, Ordering::Relaxed);

        // A worker that dies without answering would leave its dispatcher
        // waiting for a block that is never coming, so a panic is caught,
        // reported as the internal failure it is, and the decoder rebuilt.
        let mut window_err = None;
        let res = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            decode_run(&mut dec, &mut job, &mut window_err)
        })) {
            Ok(r) => r,
            Err(_) => {
                // The buffer is in the old decoder or still in the job; it
                // goes back either way.
                let salvaged = dec.take_block_buf();
                if job.out.capacity() == 0 {
                    job.out = salvaged;
                }
                dec = match Lzma2Decoder::new_probs_only(dict_prop) {
                    Ok(d) => d,
                    Err(e) => {
                        decoding.fetch_sub(1, Ordering::Relaxed);
                        let _ = tx.send(Done {
                            index: job.index,
                            out_offset: job.out_offset,
                            unpacked_len: job.unpacked_len,
                            res: Err(e),
                            out: job.out,
                            packed: job.packed,
                            read: job.read,
                            held: job.held,
                            window_err: None,
                            #[cfg(feature = "crc")]
                            checks: None,
                        });
                        return;
                    }
                };
                Err(Error::InternalFailure)
            }
        };
        // Checksummed here, on the worker, over the bytes it just produced -
        // never on whoever drains the output. See [`crate::checksum`].
        #[cfg(feature = "crc")]
        let checks = if res.is_ok() && !job.plan.is_none() {
            let mut seg = Segmenter::new(&job.plan, job.out_offset);
            seg.update(dec.dic_slice(0, job.unpacked_len));
            Some(seg.finish())
        } else {
            None
        };

        // A run refused before its buffer reached the decoder left it in the
        // job.
        let mut out = dec.take_block_buf();
        if out.capacity() == 0 {
            out = core::mem::take(&mut job.out);
        }
        decoding.fetch_sub(1, Ordering::Relaxed);
        if tx
            .send(Done {
                index: job.index,
                out_offset: job.out_offset,
                unpacked_len: job.unpacked_len,
                res,
                out,
                packed: job.packed,
                read: job.read,
                held: job.held,
                window_err,
                #[cfg(feature = "crc")]
                checks,
            })
            .is_err()
        {
            return;
        }
    }
}

/// Decodes one whole run into the buffer the job carries.
///
/// C: `Lzma2DecMt_MtCallback_Code`, minus the partial-block bookkeeping: the
/// run's length is known from its headers before it is dispatched, so a
/// worker either decodes all of it or the stream is corrupt.
fn decode_run(
    dec: &mut Lzma2Decoder,
    job: &mut Job,
    window_err: &mut Option<crate::WindowAllocError>,
) -> Result<(), Error> {
    let want = job.unpacked_len;

    // A run over the backing's in-RAM limit is decoded into a window: the
    // one it came with, or one asked for here, on the worker, as the xz
    // pool asks for a block's. The dispatcher sends a window only when it is
    // big enough, so a window is asked for only when the job has none.
    if job.out.len() < want && job.window.as_ref().is_some_and(|w| w.covers(want)) {
        // Released before the allocator is asked: a worker holds one window.
        job.out = DicBuf::default();
        match crate::window::lend(job.window.as_ref(), want) {
            Ok(Some(mem)) => job.out = DicBuf::Caller(mem),
            Ok(None) => {}
            Err(r) => {
                let (e, source) = r.into_parts();
                *window_err = source;
                return Err(e);
            }
        }
    }
    // The buffer is grown, never shrunk and never re-zeroed: `dicBufSize` says
    // how much of it this run uses, so a stream of unequal runs does not pay
    // to clear the whole thing every time.
    // A refused reservation leaves the buffer in the job, to go back.
    if let DicBuf::Owned(out) = &mut job.out
        && out.len() < want
    {
        let more = want - out.len();
        out.try_reserve_exact(more).map_err(|_| Error::Alloc)?;
        out.resize(want, 0u8);
    }
    dec.set_block_buf(core::mem::take(&mut job.out), want)?;

    // Read here a piece at a time, when the run was not handed over: only the
    // piece being decoded is held.
    if let Some(read) = job.read.as_mut() {
        while let Some((bytes, last)) = read.next()? {
            let finish = if last {
                FinishMode::End
            } else {
                FinishMode::Any
            };
            if dec.decode_block(want, bytes, finish)?.0 != bytes.len() {
                return Err(Error::CorruptData);
            }
        }
        if dec.dic_pos() != want {
            return Err(Error::CorruptData);
        }
        return Ok(());
    }

    // The run arrives as the pieces of input it spans, and it is decoded a
    // piece at a time. The block decoder keeps its state between calls, so
    // this is the same decode as one over a contiguous copy of the run, at the
    // cost of one call per piece instead of one memcpy of the whole run. Only
    // the last piece may finish the block; the earlier ones must be consumed
    // whole, which is what says the run was handed over intact.
    let mut packed = 0usize;
    let mut used = 0usize;
    let last = job.packed.len().saturating_sub(1);
    for (i, seg) in job.packed.iter().enumerate() {
        let bytes = seg.bytes();
        packed += bytes.len();
        let finish = if i == last {
            FinishMode::End
        } else {
            FinishMode::Any
        };
        let (took, status) = dec.decode_block(want, bytes, finish)?;
        used += took;
        let _ = status;
        if i != last && took != bytes.len() {
            return Err(Error::CorruptData);
        }
    }

    // The run's boundaries came from its own chunk headers, so a worker that
    // did not consume exactly the run, or did not produce exactly what the
    // headers promised, was given something that does not decode.
    if used != packed || dec.dic_pos() != want {
        return Err(Error::CorruptData);
    }
    // The status itself says nothing useful here. A run ends at the next run's
    // control byte, which is not part of the job, so the decoder reports that
    // it wants more input even though the run is complete; what makes it
    // complete is the two counts above, which come from the run's own headers.
    Ok(())
}

/// Maps a decode result onto the located error the caller gets.
pub(crate) fn locate(index: u64, out_offset: u64, e: Error) -> Error {
    match e {
        Error::CorruptData => Error::CorruptRun { index, out_offset },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::{Job, Pool};

    #[test]
    fn failed_decoder_setup_does_not_leave_a_worker_handle() {
        let mut pool = Pool::new(u8::MAX);
        pool.grow();
        assert_eq!(pool.spawned(), 0);
        assert_eq!(pool.live(), 0);
        pool.shutdown();
    }

    /// A worker counts as live from the moment the pool holds its handle, not
    /// from the moment the OS gets round to running it.
    ///
    /// A spawned thread has not executed anything when `spawn` returns. While
    /// the count was the worker's own first act, the pool understated itself
    /// for as long as the thread sat unscheduled: invisible on an idle
    /// machine, and on a loaded two-core runner wide enough that eight
    /// handles reported six live workers.
    ///
    /// Read with no pause between growing and asking, which is where the old
    /// count was always wrong and the new one cannot be.
    #[test]
    fn a_worker_is_live_before_it_is_scheduled() {
        let mut pool = Pool::new(0);
        for _ in 0..8 {
            pool.grow();
            assert_eq!(pool.live(), pool.spawned(), "a handle with no live worker");
        }
        pool.shutdown();
        assert_eq!(pool.live(), 0, "a worker outlived shutdown");
    }

    /// A job on the channel that no worker has taken is not being decoded.
    ///
    /// A pool with no workers is where that is certain: the job is queued and
    /// nothing can receive it, so a count raised on dispatch reports a run
    /// being decoded that nobody is decoding.
    #[test]
    fn a_queued_job_is_not_counted_as_decoding() {
        let pool = Pool::new(0);
        pool.dispatch(Job {
            index: 0,
            out_offset: 0,
            unpacked_len: 0,
            packed: alloc::vec::Vec::new(),
            read: None,
            out: crate::buffer::DicBuf::default(),
            window: None,
            held: 0,
            #[cfg(feature = "crc")]
            plan: crate::mt::checksum::ChecksumPlan::none(),
        })
        .expect("dispatch");
        assert_eq!(pool.decoding(), 0);
    }

    /// A run whose buffer cannot be grown is refused, and the buffer it
    /// carried comes back with the refusal for the next run to use.
    #[test]
    fn a_refused_run_returns_its_recycled_buffer() {
        let mut pool = Pool::new(16);
        pool.grow();
        let mut out = alloc::vec::Vec::new();
        out.reserve_exact(1 << 16);
        pool.dispatch(Job {
            index: 0,
            out_offset: 0,
            unpacked_len: usize::MAX,
            packed: alloc::vec::Vec::new(),
            read: None,
            out: crate::buffer::DicBuf::Owned(out),
            window: None,
            held: 0,
            #[cfg(feature = "crc")]
            plan: crate::mt::checksum::ChecksumPlan::none(),
        })
        .expect("dispatch");
        let done = pool.collect().expect("an answer");
        assert!(matches!(done.res, Err(crate::Error::Alloc)));
        assert!(done.out.capacity() >= 1 << 16, "the buffer was lost");
        pool.shutdown();
    }
}
