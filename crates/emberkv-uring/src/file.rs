//! File operations of the driver: kernel results turned into the core's
//! results, and the bookkeeping of what waits, what is with the kernel and
//! what must wait for a `Trim` (`docs/architecture.md` section 16).
//!
//! Nothing here talks to the kernel; `driver.rs` submits what
//! [`FileOps::start_next`] picks and reports completions to
//! [`FileOps::finish`].

use std::collections::{BTreeMap, VecDeque};
use std::io;

use emberkv_buf::{AlignedBuf, ALIGN};
use emberkv_core::api::{IoBuf, IoError, IoId};
use emberkv_core::consts::BLOCK;

#[cfg(test)]
use crate::conn::FreeProbe;
use crate::driver::ID_MASK;

/// Most reads, writes and syncs with the kernel at once.
pub(crate) const FILE_OPS_MAX: usize = 512;
/// Most `Trim` chunks with the kernel at once. They have their own quota, so a
/// large `Trim` while the store opens does not take the place of reads.
pub(crate) const TRIM_OPS_MAX: usize = 4;
/// Longest `Trim` chunk in bytes; a longer `Trim` is cut into several, so a
/// write waits only for the chunks it touches.
pub(crate) const TRIM_CHUNK: u64 = 64 << 20;

/// End of the offsets a file can have (`loff_t` is signed). It also keeps out
/// offset -1, which the kernel reads as "the current position".
const FILE_END_MAX: u64 = i64::MAX as u64;

// ---------------------------------------------------------------------------
// Kernel results
// ---------------------------------------------------------------------------

/// Result of a read of `want` bytes: anything but exactly `want` is an error.
pub(crate) fn read_result(res: i32, want: u32) -> Result<(), IoError> {
    match u32::try_from(res) {
        Ok(got) if got == want => Ok(()),
        Ok(_) => Err(IoError::ShortRead),
        Err(_) => Err(os_error(res)),
    }
}

/// Result of a write of `want` bytes. A short write, even of 0 bytes, is `EIO`:
/// taking it for a success would confirm a record that is partly missing.
pub(crate) fn write_result(res: i32, want: u32) -> Result<(), IoError> {
    match u32::try_from(res) {
        Ok(got) if got == want => Ok(()),
        Ok(_) => Err(IoError::Os(libc::EIO)),
        Err(_) => Err(os_error(res)),
    }
}

/// Result of a sync.
pub(crate) fn sync_result(res: i32) -> Result<(), IoError> {
    if res < 0 {
        Err(os_error(res))
    } else {
        Ok(())
    }
}

/// The error of a negative kernel result.
fn os_error(res: i32) -> IoError {
    IoError::Os(res.saturating_neg())
}

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

/// One file operation. It owns its buffer from before it is submitted until its
/// completion is reaped.
pub(crate) enum FileOp {
    Read {
        io: IoId,
        offset: u64,
        buf: AlignedBuf,
    },
    Write {
        io: IoId,
        offset: u64,
        buf: IoBuf,
    },
    Sync {
        io: IoId,
    },
    /// One chunk of an `Action::Trim`.
    Trim {
        offset: u64,
        len: u64,
    },
}

/// The bytes of a write; `None` when a shared window does not fit its buffer.
pub(crate) fn window(buf: &IoBuf) -> Option<&[u8]> {
    match buf {
        IoBuf::Owned(buf) => Some(buf.as_slice()),
        IoBuf::Shared { buf, start, len } => {
            let first = usize::try_from(*start).ok()?;
            let end = first.checked_add(usize::try_from(*len).ok()?)?;
            buf.as_slice().get(first..end)
        }
    }
}

/// The error for a file action that breaks the rules of
/// `docs/architecture.md` section 4.1: a bug of the machine.
fn bad_action(name: &str, offset: u64, len: u64, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("the machine emitted a bad {name} (offset {offset}, length {len}): {why}"),
    )
}

/// Checks that a range is not empty, is made of whole blocks and lies within
/// the offsets a file can have.
fn check_range(name: &str, offset: u64, len: u64) -> io::Result<()> {
    let block = u64::from(BLOCK);
    let why = if len == 0 {
        "the length is 0"
    } else if !offset.is_multiple_of(block) || !len.is_multiple_of(block) {
        "not a multiple of BLOCK"
    } else if offset.checked_add(len).is_none_or(|end| end > FILE_END_MAX) {
        "past the largest file offset"
    } else {
        return Ok(());
    };
    Err(bad_action(name, offset, len, why))
}

/// Whether two non-empty ranges share a byte.
fn overlap(a_offset: u64, a_len: u64, b_offset: u64, b_len: u64) -> bool {
    a_offset < b_offset.saturating_add(b_len) && b_offset < a_offset.saturating_add(a_len)
}

// ---------------------------------------------------------------------------
// Bookkeeping
// ---------------------------------------------------------------------------

/// A `Trim` chunk that is not finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Chunk {
    seq: u64,
    offset: u64,
    len: u64,
    /// A held write waits for this chunk (kept up to date while it is queued).
    awaited: bool,
}

/// A write put aside until the `Trim` chunks it touches are finished.
struct HeldWrite {
    op: FileOp,
    /// Sequence numbers of those chunks; never empty.
    waits_for: Vec<u64>,
}

/// An operation with the kernel.
struct InKernel {
    op: FileOp,
    /// Test-only: runs when the entry leaves the table (not when it is leaked).
    #[cfg(test)]
    probe: Option<FreeProbe>,
}

/// Every file operation that is not finished, by sequence number. Numbers grow
/// in the order of the actions and are never reused.
#[derive(Default)]
pub(crate) struct FileOps {
    next_seq: u64,
    /// Reads, writes and syncs that may be submitted, lowest number first. A
    /// write that was held comes back under its own number, so submission
    /// stays in action order. No limit on the length.
    ready: BTreeMap<u64, FileOp>,
    held: BTreeMap<u64, HeldWrite>,
    /// `Trim` chunks not submitted yet: first the awaited ones, in the order in
    /// which writes began to wait for them, then the others.
    trims: VecDeque<Chunk>,
    /// `Trim` chunks with the kernel; each is in `in_kernel` too.
    trims_in_kernel: Vec<Chunk>,
    /// What the kernel has. An entry leaves only through [`FileOps::finish`],
    /// or through [`FileOps::put_back`] when it was never pushed.
    in_kernel: BTreeMap<u64, InKernel>,
}

impl FileOps {
    fn take_seq(&mut self) -> io::Result<u64> {
        let seq = self.next_seq;
        if seq > ID_MASK {
            // After 2^56 operations; numbers must not repeat.
            return Err(io::Error::other("out of file operation numbers"));
        }
        self.next_seq += 1;
        Ok(seq)
    }

    /// Queues a read of `len` bytes and allocates its buffer.
    pub(crate) fn read(&mut self, io: IoId, offset: u64, len: u32) -> io::Result<()> {
        check_range("Read", offset, u64::from(len))?;
        let buf = usize::try_from(len)
            .ok()
            .and_then(AlignedBuf::zeroed)
            .ok_or_else(|| bad_action("Read", offset, u64::from(len), "no buffer that long"))?;
        let seq = self.take_seq()?;
        self.ready.insert(seq, FileOp::Read { io, offset, buf });
        Ok(())
    }

    /// Queues a write, or puts it aside if it touches a `Trim` chunk that is
    /// not finished. The chunks it waits for go before those no write waits
    /// for, but behind those awaited already, so newer writes cannot keep an
    /// old one waiting for ever.
    pub(crate) fn write(&mut self, io: IoId, offset: u64, buf: IoBuf) -> io::Result<()> {
        let Some(bytes) = window(&buf) else {
            return Err(bad_action("Write", offset, 0, "window outside its buffer"));
        };
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        check_range("Write", offset, len)?;
        if u32::try_from(len).is_err() {
            return Err(bad_action("Write", offset, len, "longer than u32::MAX"));
        }
        if !(bytes.as_ptr() as usize).is_multiple_of(ALIGN) {
            return Err(bad_action("Write", offset, len, "unaligned buffer"));
        }
        let seq = self.take_seq()?;
        let op = FileOp::Write { io, offset, buf };
        let touches = |c: &Chunk| overlap(offset, len, c.offset, c.len);
        let waits_for: Vec<u64> = self
            .trims_in_kernel
            .iter()
            .chain(&self.trims)
            .filter(|c| touches(c))
            .map(|c| c.seq)
            .collect();
        let mut newly_awaited = false;
        for chunk in self.trims.iter_mut().filter(|c| !c.awaited) {
            chunk.awaited = touches(chunk);
            newly_awaited |= chunk.awaited;
        }
        if newly_awaited {
            // Stable: the chunks awaited before stay first.
            self.trims.make_contiguous().sort_by_key(|c| !c.awaited);
        }
        if waits_for.is_empty() {
            self.ready.insert(seq, op);
        } else {
            self.held.insert(seq, HeldWrite { op, waits_for });
        }
        Ok(())
    }

    /// Queues a sync.
    pub(crate) fn sync(&mut self, io: IoId) -> io::Result<()> {
        let seq = self.take_seq()?;
        self.ready.insert(seq, FileOp::Sync { io });
        Ok(())
    }

    /// Queues a `Trim`, cut into chunks of at most [`TRIM_CHUNK`].
    pub(crate) fn trim(&mut self, offset: u64, len: u64) -> io::Result<()> {
        check_range("Trim", offset, len)?;
        let mut done = 0;
        while done < len {
            let chunk = Chunk {
                seq: self.take_seq()?,
                // No overflow: `check_range` bounds `offset + len`.
                offset: offset + done,
                len: TRIM_CHUNK.min(len - done),
                awaited: false,
            };
            done += chunk.len;
            self.trims.push_back(chunk);
        }
        Ok(())
    }

    /// Picks the next operation the limits allow and moves it to the table of
    /// what the kernel has. The caller pushes it to the ring, or gives it back
    /// with [`FileOps::put_back`].
    pub(crate) fn start_next(&mut self) -> Option<(u64, &mut FileOp)> {
        let ops_in_kernel = self.in_kernel.len() - self.trims_in_kernel.len();
        let (seq, op) = if self.trims_in_kernel.len() < TRIM_OPS_MAX && !self.trims.is_empty() {
            let chunk = self.trims.pop_front()?;
            self.trims_in_kernel.push(chunk);
            let Chunk {
                seq, offset, len, ..
            } = chunk;
            (seq, FileOp::Trim { offset, len })
        } else if ops_in_kernel < FILE_OPS_MAX {
            self.ready.pop_first()?
        } else {
            return None;
        };
        let entry = InKernel {
            op,
            #[cfg(test)]
            probe: None,
        };
        // Numbers are unique, so this never replaces an entry.
        let slot = self.in_kernel.entry(seq).or_insert(entry);
        Some((seq, &mut slot.op))
    }

    /// Undoes [`FileOps::start_next`] for an operation that was not pushed to
    /// the ring: it is the first of its queue again.
    pub(crate) fn put_back(&mut self, seq: u64) {
        let Some(entry) = self.in_kernel.remove(&seq) else {
            return;
        };
        if let Some(at) = self.trims_in_kernel.iter().position(|c| c.seq == seq) {
            let chunk = self.trims_in_kernel.remove(at);
            self.trims.push_front(chunk);
        } else {
            self.ready.insert(seq, entry.op);
        }
    }

    /// Takes out the operation whose completion was reaped; `None` for an
    /// unknown number. The end of a `Trim` chunk, whatever its result, frees
    /// the writes that waited for nothing else.
    pub(crate) fn finish(&mut self, seq: u64) -> Option<FileOp> {
        let entry = self.in_kernel.remove(&seq)?;
        if matches!(entry.op, FileOp::Trim { .. }) {
            self.trims_in_kernel.retain(|c| c.seq != seq);
            for write in self.held.values_mut() {
                write.waits_for.retain(|&s| s != seq);
            }
            let free = self.held.extract_if(.., |_, w| w.waits_for.is_empty());
            self.ready.extend(free.map(|(seq, w)| (seq, w.op)));
        }
        Some(entry.op)
    }

    /// Forgets every operation that was not started; what the kernel has stays.
    pub(crate) fn drop_waiting(&mut self) {
        self.ready.clear();
        self.held.clear();
        self.trims.clear();
    }

    /// Operations with the kernel, `Trim` chunks included.
    #[cfg(test)]
    pub(crate) fn in_kernel(&self) -> usize {
        self.in_kernel.len()
    }

    /// Operations not started: `(ready, held writes, Trim chunks)`.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> (usize, usize, usize) {
        (self.ready.len(), self.held.len(), self.trims.len())
    }

    /// Runs `probe` when operation `seq` leaves the table.
    #[cfg(test)]
    pub(crate) fn set_probe(&mut self, seq: u64, probe: FreeProbe) {
        if let Some(entry) = self.in_kernel.get_mut(&seq) {
            entry.probe = Some(probe);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    const B: u64 = BLOCK as u64;

    fn owned(blocks: usize) -> IoBuf {
        IoBuf::Owned(AlignedBuf::zeroed(blocks * ALIGN).expect("buffer"))
    }

    /// Starts everything the limits allow; `(seq, short name)` in start order.
    fn start_all(f: &mut FileOps) -> Vec<(u64, String)> {
        let mut started = Vec::new();
        while let Some((seq, op)) = f.start_next() {
            started.push((seq, name(op)));
        }
        started
    }

    fn name(op: &FileOp) -> String {
        match op {
            FileOp::Read { io, .. } => format!("r{}", io.0),
            FileOp::Write { io, .. } => format!("w{}", io.0),
            FileOp::Sync { io } => format!("s{}", io.0),
            FileOp::Trim { offset, len } => format!("t{}+{}", offset / B, len / B),
        }
    }

    fn names(started: &[(u64, String)]) -> Vec<&str> {
        started.iter().map(|(_, n)| n.as_str()).collect()
    }

    // The limits of the contract.
    #[test]
    fn limits_are_those_of_the_contract() {
        assert_eq!((FILE_OPS_MAX, TRIM_OPS_MAX), (512, 4));
        assert_eq!(TRIM_CHUNK, 64 * 1024 * 1024);
    }

    // Criterion 3.
    #[test]
    fn c3_only_the_exact_length_is_a_success() {
        const LEN: u32 = 1 << 20;
        let len = LEN as i32;
        assert_eq!(read_result(len, LEN), Ok(()));
        assert_eq!(write_result(len, LEN), Ok(()));
        for short in [len - 4096, len - 1, 4096, 1, 0, len + 4096] {
            assert_eq!(read_result(short, LEN), Err(IoError::ShortRead), "{short}");
            let eio = Err(IoError::Os(libc::EIO));
            assert_eq!(write_result(short, LEN), eio, "{short}");
        }
        for errno in [libc::EINTR, libc::EAGAIN, libc::ENOSPC, libc::ECANCELED] {
            let err = Err(IoError::Os(errno));
            assert_eq!(read_result(-errno, LEN), err);
            assert_eq!(write_result(-errno, LEN), err);
            assert_eq!(sync_result(-errno), err);
        }
        assert_eq!(sync_result(0), Ok(()));
        // The one value without a positive counterpart does not panic.
        assert!(read_result(i32::MIN, LEN).is_err());
        assert!(write_result(i32::MIN, LEN).is_err());
        assert!(sync_result(i32::MIN).is_err());
    }

    // Criterion 2: operations start in the order of the actions.
    #[test]
    fn c2_operations_start_in_action_order() {
        let mut f = FileOps::default();
        f.write(IoId(9), 0, owned(1)).expect("write");
        f.read(IoId(3), B, BLOCK).expect("read");
        f.sync(IoId(7)).expect("sync");
        f.write(IoId(1), 0, owned(1)).expect("write");
        assert_eq!(names(&start_all(&mut f)), ["w9", "r3", "s7", "w1"]);
    }

    // Criterion 5, the limit: 512 at a time, the rest waits in order; Trim
    // chunks have 4 places of their own.
    #[test]
    fn c5_limits_on_what_the_kernel_has() {
        let mut f = FileOps::default();
        for i in 0..10_000 {
            f.read(IoId(i), 0, BLOCK).expect("read");
        }
        f.trim(0, 10 * TRIM_CHUNK).expect("trim");
        let started = start_all(&mut f);
        let trims = started.iter().filter(|(_, n)| n.starts_with('t')).count();
        assert_eq!((started.len() - trims, trims), (512, 4));
        assert_eq!(f.in_kernel(), 516);
        // A finished read makes room for a read, a finished chunk for a chunk.
        let first = |c| started.iter().find(|(_, n)| n.starts_with(c)).expect("op");
        assert!(f.finish(first('r').0).is_some());
        assert_eq!(names(&start_all(&mut f)), ["r512"]);
        assert!(f.finish(first('t').0).is_some());
        let chunk = TRIM_CHUNK / B;
        assert_eq!(
            names(&start_all(&mut f)),
            [format!("t{}+{chunk}", 4 * chunk)]
        );
        // Each number is finished once.
        assert!(f.finish(first('r').0).is_none());
        assert_eq!(f.in_kernel(), 516);
    }

    #[test]
    fn put_back_keeps_the_order() {
        let mut f = FileOps::default();
        f.trim(0, 2 * TRIM_CHUNK).expect("trim");
        f.read(IoId(1), 0, BLOCK).expect("read");
        f.read(IoId(2), 0, BLOCK).expect("read");
        let (trim, _) = f.start_next().expect("trim");
        f.put_back(trim);
        assert_eq!((f.in_kernel(), f.waiting()), (0, (2, 0, 2)));
        let started = start_all(&mut f);
        assert_eq!(started[0].0, trim);
        assert_eq!(names(&started)[2..], ["r1", "r2"]);
        f.put_back(started[3].0);
        f.put_back(started[2].0);
        assert_eq!(names(&start_all(&mut f)), ["r1", "r2"]);
    }

    // A Trim is cut into chunks of at most 64 MiB that cover it exactly.
    #[test]
    fn trim_is_cut_into_chunks() {
        let chunk = TRIM_CHUNK / B;
        for (len, want) in [
            (B, vec![(5, 1)]),
            (TRIM_CHUNK, vec![(5, chunk)]),
            (TRIM_CHUNK + B, vec![(5, chunk), (5 + chunk, 1)]),
            (
                2 * TRIM_CHUNK + 3 * B,
                vec![(5, chunk), (5 + chunk, chunk), (5 + 2 * chunk, 3)],
            ),
        ] {
            let mut f = FileOps::default();
            f.trim(5 * B, len).expect("trim");
            let want: Vec<String> = want.iter().map(|(o, l)| format!("t{o}+{l}")).collect();
            assert_eq!(names(&start_all(&mut f)), want);
        }
    }

    // Criterion 6: a write is held only by unfinished chunks it touches that
    // came before it, until the last of them ends; later operations pass it.
    #[test]
    fn c6_write_waits_for_every_earlier_trim_chunk_it_touches() {
        let mut f = FileOps::default();
        // Blocks 10..20 and 20..30, the second still queued behind three others.
        f.trim(10 * B, 10 * B).expect("trim");
        for _ in 0..3 {
            f.trim(100 * B, B).expect("trim");
        }
        f.trim(20 * B, 10 * B).expect("trim");
        let trims = start_all(&mut f);
        assert_eq!(trims.len(), 4);
        f.write(IoId(1), 19 * B, owned(2)).expect("write");
        f.write(IoId(2), 9 * B, owned(1)).expect("write"); // ends where the trim starts
        f.write(IoId(3), 30 * B, owned(1)).expect("write"); // starts where it ends
        f.write(IoId(4), 10 * B, owned(1)).expect("write"); // first block
        f.write(IoId(5), 29 * B, owned(1)).expect("write"); // last block
        f.read(IoId(6), 15 * B, BLOCK).expect("read");
        f.sync(IoId(7)).expect("sync");
        assert_eq!(names(&start_all(&mut f)), ["w2", "w3", "r6", "s7"]);
        assert_eq!(f.waiting(), (0, 3, 1));

        // The first chunk ends: write 4 is free, write 1 still waits for the
        // second one, which now has a place in the kernel.
        assert!(matches!(f.finish(trims[0].0), Some(FileOp::Trim { .. })));
        let next = start_all(&mut f);
        assert_eq!(names(&next), ["t20+10", "w4"]);
        assert_eq!(f.waiting(), (0, 2, 0));
        // A Trim emitted after the writes does not hold them.
        f.trim(19 * B, 2 * B).expect("trim");
        assert!(f.finish(next[0].0).is_some());
        assert_eq!(names(&start_all(&mut f)), ["t19+2", "w1", "w5"]);
        assert_eq!(f.waiting(), (0, 0, 0));
    }

    // Criterion 6: the chunk a write waits for overtakes the other chunks.
    #[test]
    fn c6_awaited_chunk_goes_to_the_head_of_the_queue() {
        let mut f = FileOps::default();
        f.trim(0, 20 * TRIM_CHUNK).expect("trim");
        let running = start_all(&mut f);
        // The last block of chunk 14 and the first of chunk 15.
        f.write(IoId(1), 15 * TRIM_CHUNK - B, owned(2))
            .expect("write");
        assert_eq!(f.waiting(), (0, 1, 16));
        for (seq, _) in &running {
            f.finish(*seq).expect("chunk");
        }
        let next = start_all(&mut f);
        let chunk = TRIM_CHUNK / B;
        let want: Vec<String> = [14, 15, 4, 5]
            .iter()
            .map(|i| format!("t{}+{chunk}", i * chunk))
            .collect();
        assert_eq!(names(&next), want);
        f.finish(next[0].0).expect("chunk");
        assert_eq!(f.waiting().1, 1);
        f.finish(next[1].0).expect("chunk");
        assert_eq!(f.waiting().1, 0);
    }

    // Awaited chunks are served oldest first: with a new `Trim` and a write
    // into it at every step, faster than chunks end, the first held write still
    // gets its chunk first.
    #[test]
    fn old_held_write_is_not_overtaken_for_ever() {
        let mut f = FileOps::default();
        f.trim(0, 8 * TRIM_CHUNK).expect("trim");
        let mut running: VecDeque<u64> = start_all(&mut f).iter().map(|s| s.0).collect();
        f.write(IoId(0), 7 * TRIM_CHUNK, owned(1)).expect("write");
        // Given back by a full ring, the chunk keeps its place.
        f.finish(running.pop_front().expect("chunk"))
            .expect("chunk");
        let (seq, _) = f.start_next().expect("chunk");
        f.put_back(seq);
        f.write(IoId(1), 6 * TRIM_CHUNK, owned(1)).expect("write");
        let mut order = Vec::new();
        for step in 0..10 {
            for i in 0..2 {
                let (io, at) = (2 + 2 * step + i, (100 + 2 * step + i) * TRIM_CHUNK);
                f.trim(at, B).expect("trim");
                f.write(IoId(io), at, owned(1)).expect("write");
            }
            for (seq, name) in start_all(&mut f) {
                if name.starts_with('t') {
                    running.push_back(seq);
                } else {
                    order.push(name);
                }
            }
            f.finish(running.pop_front().expect("chunk"))
                .expect("chunk");
        }
        // The three chunks running at the start end first, then one write a step.
        assert_eq!(order, ["w0", "w1", "w2", "w3", "w4", "w5"]);
    }

    // A held write comes back under its own number: before what came after it.
    #[test]
    fn freed_write_keeps_its_place_in_the_order() {
        let mut f = FileOps::default();
        f.trim(0, B).expect("trim");
        let (trim, _) = f.start_next().expect("trim");
        f.write(IoId(1), 0, owned(1)).expect("write");
        f.write(IoId(2), 0, owned(1)).expect("write");
        f.read(IoId(3), 0, BLOCK).expect("read");
        f.finish(trim).expect("trim");
        assert_eq!(names(&start_all(&mut f)), ["w1", "w2", "r3"]);
    }

    // Actions that break the alignment rules are errors that name the action.
    #[test]
    fn bad_ranges_and_windows_are_refused() {
        let mut f = FileOps::default();
        let last = (i64::MAX as u64 + 1) - B;
        for (offset, len) in [
            (1, BLOCK),
            (B - 512, BLOCK),
            (0, 0),
            (0, BLOCK - 1),
            (0, 512),
            (last, BLOCK),
            (u64::MAX - B + 1, BLOCK),
        ] {
            let err = f.read(IoId(0), offset, len).expect_err("read");
            assert!(err.to_string().contains("Read"), "{err}");
            let err = f.trim(offset, u64::from(len)).expect_err("trim");
            assert!(err.to_string().contains("Trim"), "{err}");
        }
        for offset in [1, 512, last, u64::MAX] {
            let err = f.write(IoId(0), offset, owned(1)).expect_err("write");
            assert!(err.to_string().contains("Write"), "{err}");
        }
        let shared = Rc::new(AlignedBuf::zeroed(4 * ALIGN).expect("buffer"));
        let window = |start, len| IoBuf::Shared {
            buf: shared.clone(),
            start,
            len,
        };
        for (start, len) in [
            (512, BLOCK),           // unaligned address
            (0, 0),                 // empty
            (0, 512),               // part of a block
            (3 * BLOCK, 2 * BLOCK), // past the end
            (4 * BLOCK, BLOCK),
            (u32::MAX, u32::MAX),
        ] {
            assert!(
                f.write(IoId(0), 0, window(start, len)).is_err(),
                "window {start}+{len}"
            );
        }
        assert_eq!(f.waiting(), (0, 0, 0));
        assert_eq!(Rc::strong_count(&shared), 1);
        f.write(IoId(0), last - B, window(3 * BLOCK, BLOCK))
            .expect("the last window of the last range");
    }

    #[test]
    fn numbers_end_at_the_mask_and_never_wrap() {
        let mut f = FileOps {
            next_seq: ID_MASK,
            ..FileOps::default()
        };
        f.sync(IoId(1)).expect("last number");
        assert!(f.sync(IoId(2)).is_err());
        assert!(f.read(IoId(2), 0, BLOCK).is_err());
        assert_eq!(names(&start_all(&mut f)), ["s1"]);
    }

    #[test]
    fn drop_waiting_leaves_what_the_kernel_has() {
        let mut f = FileOps::default();
        f.trim(0, 6 * TRIM_CHUNK).expect("trim");
        start_all(&mut f);
        f.write(IoId(1), 0, owned(1)).expect("write");
        f.read(IoId(2), 0, BLOCK).expect("read");
        assert_eq!(f.waiting(), (1, 1, 2));
        f.drop_waiting();
        assert_eq!((f.waiting(), f.in_kernel()), ((0, 0, 0), 4));
    }
}
