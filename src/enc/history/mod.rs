//! Parallel LZMA2 with a shared lookback for long repeated regions.
//! Match scans run independently. A one-element channel per boundary
//! transfers ownership of the adaptive state in stream order.
mod kernel;
mod range;

use crate::{
    Lzma2Encoder, LzmaEncProps,
    crc::{crc32, crc32_combine},
};
use std::{
    io::{self, Read, Write},
    sync::mpsc,
    thread,
};

const DICTIONARY: usize = 1 << 22;
type State = Option<Box<range::Pack>>;
struct Job {
    data: Vec<u8>,
    out: Vec<u8>,
    crc: u32,
    start: usize,
}
struct Work {
    job: Job,
    incoming: mpsc::Receiver<State>,
    next: mpsc::SyncSender<State>,
}
fn closed<T>(_: T) -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "LZMA2 worker stopped")
}

#[derive(Default)]
struct Worker {
    codec: Option<Lzma2Encoder>,
    runs: Vec<(usize, usize, usize)>,
    index: Vec<u32>,
}
impl Worker {
    fn encode(&mut self, work: Work) -> io::Result<Job> {
        let Work {
            mut job,
            incoming,
            next,
        } = work;
        let src = &job.data[job.start..];
        job.crc = crc32(src);
        job.out.clear();
        let fast = kernel::scan(&job.data, job.start, &mut self.runs, &mut self.index);
        let state = incoming.recv().map_err(closed)?;
        if fast {
            let mut model = state.unwrap_or_else(|| Box::new(range::Pack::new(job.start)));
            kernel::emit(&mut model, &job.data, job.start, &self.runs, &mut job.out);
            next.send(Some(model)).map_err(closed)?;
        } else {
            // This independent stream begins with a dictionary reset. Its successor
            // can proceed immediately, even while this job is still encoding.
            next.send(None).map_err(closed)?;
            if let Some(model) = state {
                model.close(&mut job.out)
            }
            if self.codec.is_none() {
                let props = LzmaEncProps::new()
                    .with_level(3)
                    .with_dict_size(DICTIONARY as u32)
                    .with_num_threads(1);
                self.codec = Some(Lzma2Encoder::new(&props).map_err(io::Error::other)?);
            }
            let coder = self
                .codec
                .as_mut()
                .ok_or_else(|| io::Error::other("missing LZMA2 encoder"))?;
            coder.set_data_size(src.len() as u64);
            coder
                .encode_slice(src, &mut job.out)
                .map_err(io::Error::other)?;
            // Only the outer stream owns the final end marker.
            if job.out.pop() != Some(0) {
                return Err(io::Error::other("missing LZMA2 terminator"));
            }
        }
        Ok(job)
    }
}

impl Job {
    fn read(
        &mut self,
        input: &mut dyn Read,
        history: &mut Vec<u8>,
        block: usize,
    ) -> io::Result<bool> {
        self.start = history.len();
        self.data.clear();
        self.data
            .try_reserve_exact(self.start + block)
            .map_err(io::Error::other)?;
        self.data.extend_from_slice(history);
        let n = input.take(block as u64).read_to_end(&mut self.data)?;
        if n == block {
            history.clear();
            history.extend_from_slice(&self.data[self.start + n - DICTIONARY..]);
        }
        Ok(n != 0)
    }
}

/// Write a raw LZMA2 stream with a 4 MiB dictionary (property byte 20).
/// Returns the uncompressed length and CRC-32. Both I/O endpoints stay on
/// the calling thread. Read to EOF and discard any partial output on error.
///
/// This opt-in level-3 variant targets long repeated regions. It can emit
/// different bytes from the SDK encoders. Consecutive match-rich jobs share
/// coding state. Other jobs start independent LZMA2 blocks, so compression
/// ratio and the number of independently decodable runs depend on the input.
/// For small inputs prefer [`Lzma2Encoder`].
///
/// `workers` is 1 to 4 scoped workers in addition to the caller. `block_size`
/// is 4 to 64 MiB in bytes. Start with two workers and 16 MiB. Each worker
/// can hold an input block, a 4 MiB history prefix, a packed block, a match
/// index and a level-3 encoder. The caller keeps one spare input/output pair.
/// Use smaller values on memory-constrained targets.
///
/// # Errors
/// Returns an error for invalid parameters, thread creation, I/O or coding failures.
pub fn encode_lzma2_with_history(
    input: &mut dyn Read,
    output: &mut dyn Write,
    workers: usize,
    block_size: usize,
) -> io::Result<(u64, u32)> {
    if !(1..=4).contains(&workers) || !(DICTIONARY..=16 * DICTIONARY).contains(&block_size) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected 1-4 workers and a 4-64 MiB block",
        ));
    }
    thread::scope(|scope| {
        let mut lanes = Vec::new();
        for _ in 0..workers {
            let (queue, jobs) = mpsc::sync_channel(1);
            let (done, results) = mpsc::sync_channel(1);
            thread::Builder::new().spawn_scoped(scope, move || {
                let mut worker = Worker::default();
                for task in jobs {
                    let result = worker.encode(task);
                    let failed = result.is_err();
                    if done.send(result).is_err() || failed {
                        break;
                    }
                }
            })?;
            lanes.push((queue, results));
        }
        let mut size = 0u64;
        let mut checksum = 0;
        let mut history = Vec::new();
        let (seed, mut incoming) = mpsc::sync_channel(1);
        seed.send(None).map_err(closed)?;
        let mut spare = None;
        let mut head = 0;
        let mut active = 0;
        let mut eof = false;
        while !eof {
            let mut job = spare.take().unwrap_or_else(|| Job {
                data: Vec::new(),
                out: Vec::new(),
                start: 0,
                crc: 0,
            });
            if !job.read(input, &mut history, block_size)? {
                break;
            }
            // A short job has already seen EOF. Never read a non-fused
            // source again with an incomplete dictionary prefix.
            eof = job.data.len() - job.start < block_size;
            if active == workers {
                spare = Some(collect(&lanes[head].1, output, &mut size, &mut checksum)?);
                head = (head + 1) % workers;
                active -= 1;
            }
            let (next, rx) = mpsc::sync_channel(1);
            lanes[(head + active) % workers]
                .0
                .send(Work {
                    job,
                    incoming,
                    next,
                })
                .map_err(closed)?;
            incoming = rx;
            active += 1;
        }
        for i in 0..active {
            collect(
                &lanes[(head + i) % workers].1,
                output,
                &mut size,
                &mut checksum,
            )?;
        }
        if let Some(model) = incoming.recv().map_err(closed)? {
            let mut tail = Vec::new();
            model.close(&mut tail);
            output.write_all(&tail)?;
        }
        output.write_all(&[0])?;
        Ok((size, checksum))
    })
}

fn collect(
    rx: &mpsc::Receiver<io::Result<Job>>,
    out: &mut dyn Write,
    size: &mut u64,
    checksum: &mut u32,
) -> io::Result<Job> {
    let job = rx.recv().map_err(closed)??;
    let n = (job.data.len() - job.start) as u64;
    *size = size
        .checked_add(n)
        .ok_or_else(|| io::Error::other("input length overflow"))?;
    *checksum = crc32_combine(*checksum, job.crc, n);
    out.write_all(&job.out)?;
    Ok(job)
}
