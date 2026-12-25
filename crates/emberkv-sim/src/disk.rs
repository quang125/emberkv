//! Simulated disk of one shard (docs/sim.md section 3).
//!
//! State:
//! - `stable`: the durable bytes, stored sparsely by block; a block never written reads
//!   as zeros and takes no memory.
//! - the pending writes (not yet durable) in submission order; each is either submitted
//!   or completed.
//! - the blocks carrying an INV-10 mark.
//!
//! Reads see `stable` overlaid with the completed pending writes in submission order.
//! A sync makes durable every write completed before the sync was submitted, moving them
//! into `stable` in submission order; other pending writes keep overlaying. A crash
//! gives every pending write one of four fates (lost, torn prefix, torn with holes,
//! applied whole), applies them in submission order and forgets every pending write,
//! every pending sync and every INV-10 mark.
//!
//! Everything is kept in `BTreeMap`s and `Vec`s, and the only randomness is the `Rng`
//! given to `crash`, so the same operations give the same disk (INV-13).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use emberkv_core::api::DiskView;
use emberkv_core::consts::{BLOCK, SEG_BASE};

use crate::rng::Rng;

/// `BLOCK` as a file offset.
const BLOCK_U64: u64 = BLOCK as u64;
/// `BLOCK` as a buffer length.
const BLOCK_USIZE: usize = BLOCK as usize;
/// Unit of a torn write: a torn write is cut, or punched, at multiples of this many bytes.
const TEAR_UNIT: usize = 512;
/// Tear units in one block.
const TEARS_PER_BLOCK: usize = BLOCK_USIZE / TEAR_UNIT;
/// The fate percentages of a `CrashProfile` add up to at most this.
const PCT_TOTAL: u64 = 100;
/// A tear unit of a write torn with holes is applied with probability
/// `HOLE_APPLY_NUM / HOLE_APPLY_DEN`.
const HOLE_APPLY_NUM: u32 = 1;
const HOLE_APPLY_DEN: u32 = 2;

const _: () = assert!(BLOCK_USIZE.is_multiple_of(TEAR_UNIT));
const _: () = assert!(SEG_BASE.is_multiple_of(BLOCK_U64));

/// Source of `SimDisk` identities. An identity only lets a disk recognise its own tokens;
/// it never affects what a disk does or the random numbers it uses (INV-13).
static NEXT_DISK_ID: AtomicU64 = AtomicU64::new(0);

/// Opaque handle of a submitted write, given back to [`SimDisk::complete_write`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteToken {
    /// Identity of the issuing disk.
    disk: u64,
    /// Write id on that disk.
    id: u64,
}

/// Opaque handle of a submitted sync, given back to [`SimDisk::complete_sync`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncToken {
    /// Identity of the issuing disk.
    disk: u64,
    /// Sync id on that disk.
    id: u64,
}

/// Chances, in percent, of the fates of a pending write at a crash. The three fields add
/// up to at most 100; the rest is the chance of the write being applied whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrashProfile {
    /// Percent of pending writes lost entirely.
    pub lose_pct: u8,
    /// Percent of pending writes of which only a prefix is applied.
    pub torn_pct: u8,
    /// Percent of pending writes of which a random subset of 512-byte pieces is applied.
    pub holes_pct: u8,
}

/// How many pending writes each fate took at one crash.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CrashFates {
    /// Writes lost entirely.
    pub lost: u32,
    /// Writes of which a prefix was applied.
    pub torn_prefix: u32,
    /// Writes of which a random subset of pieces was applied.
    pub torn_holes: u32,
    /// Writes applied whole.
    pub applied: u32,
}

/// What a crash does with one pending write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    Lose,
    TornPrefix,
    TornHoles,
    Apply,
}

impl CrashProfile {
    /// Draws one fate: a single `below(100)` compared with the cumulative percentages.
    fn draw(&self, rng: &mut Rng) -> Fate {
        let lose = u64::from(self.lose_pct);
        let torn = lose + u64::from(self.torn_pct);
        let holes = torn + u64::from(self.holes_pct);
        let r = rng.below(PCT_TOTAL);
        if r < lose {
            Fate::Lose
        } else if r < torn {
            Fate::TornPrefix
        } else if r < holes {
            Fate::TornHoles
        } else {
            Fate::Apply
        }
    }

    /// Sum of the three percentages.
    fn total(&self) -> u64 {
        u64::from(self.lose_pct) + u64::from(self.torn_pct) + u64::from(self.holes_pct)
    }
}

/// A write that is not durable yet.
struct PendingWrite {
    /// Index of the first block written.
    first_block: u64,
    /// Bytes per block. `None` once the block is trimmed; a trimmed block is never
    /// applied. Emptied (no allocation) once a write that is only submitted is trimmed
    /// whole: its entry then only keeps its token valid until `complete_write`.
    blocks: Vec<Option<Box<[u8]>>>,
    /// Number of `Some` entries in `blocks`.
    live: usize,
    /// Completion sequence number; `None` while only submitted.
    done_seq: Option<u64>,
}

impl PendingWrite {
    /// The bytes this write holds for block `block`, if it holds any.
    fn block(&self, block: u64) -> Option<&[u8]> {
        let i = usize::try_from(block.checked_sub(self.first_block)?).ok()?;
        self.blocks.get(i)?.as_deref()
    }

    /// Drops block `block` of this write.
    fn drop_block(&mut self, block: u64) {
        let i = block
            .checked_sub(self.first_block)
            .and_then(|i| usize::try_from(i).ok());
        if let Some(slot) = i.and_then(|i| self.blocks.get_mut(i)) {
            if slot.take().is_some() {
                self.live -= 1;
            }
        }
    }

    /// True when every block of this write has been trimmed. Constant time, so a trim
    /// stays linear in the number of blocks it drops.
    fn is_empty(&self) -> bool {
        self.live == 0
    }
}

/// Simulated disk of one shard (docs/sim.md section 3).
pub struct SimDisk {
    /// Identity carried by the tokens of this disk.
    id: u64,
    /// File size in bytes, a multiple of `BLOCK`.
    size: u64,
    /// Durable bytes by block index; each entry is `BLOCK` bytes.
    stable: BTreeMap<u64, Box<[u8]>>,
    /// Pending writes by write id; ids grow with submission order. A completed write
    /// whose blocks are all trimmed is forgotten.
    pending: BTreeMap<u64, PendingWrite>,
    /// For each block, the ids of the pending writes that touch it, ascending.
    /// Trimmed parts are not listed; a block with no pending write has no entry.
    touching: BTreeMap<u64, Vec<u64>>,
    /// Completed pending writes: completion sequence number to write id.
    completed: BTreeMap<u64, u64>,
    /// Pending syncs: sync id to the completion sequence number at submission.
    syncs: BTreeMap<u64, u64>,
    /// Blocks carrying an INV-10 mark.
    marks: BTreeSet<u64>,
    /// Next write id, sync id and completion sequence number.
    next_write: u64,
    next_sync: u64,
    next_done: u64,
    /// First write id and first sync id issued since the last crash.
    run_first_write: u64,
    run_first_sync: u64,
}

impl fmt::Debug for SimDisk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SimDisk")
            .field("size", &self.size)
            .field("stable_blocks", &self.stable.len())
            .field("pending_writes", &self.pending.len())
            .field("pending_syncs", &self.syncs.len())
            .field("marks", &self.marks.len())
            .finish()
    }
}

/// Index of the block holding byte `offset`.
fn block_of(offset: u64) -> u64 {
    offset / BLOCK_U64
}

impl SimDisk {
    /// A disk of `size` bytes, all zero.
    ///
    /// # Panics
    ///
    /// Panics if `size` is not a multiple of `BLOCK` (a programming error).
    pub fn new(size: u64) -> SimDisk {
        assert!(
            size.is_multiple_of(BLOCK_U64),
            "SimDisk size {size} is not a multiple of BLOCK"
        );
        SimDisk {
            id: NEXT_DISK_ID.fetch_add(1, Ordering::Relaxed),
            size,
            stable: BTreeMap::new(),
            pending: BTreeMap::new(),
            touching: BTreeMap::new(),
            completed: BTreeMap::new(),
            syncs: BTreeMap::new(),
            marks: BTreeSet::new(),
            next_write: 0,
            next_sync: 0,
            next_done: 0,
            run_first_write: 0,
            run_first_sync: 0,
        }
    }

    /// File size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Checks the I/O contract of the core for a range: `offset` and `len` are multiples
    /// of `BLOCK`, `len` is not zero, and the range lies inside the file. The error starts
    /// with `IO:`. Used for every `Read` and `Trim` before calling `read` or `trim`.
    pub fn check_range(&self, offset: u64, len: u64) -> Result<(), String> {
        self.checked_block_range(offset, len).map(|_| ())
    }

    /// [`SimDisk::check_range`], returning the range as block indices `first..end`.
    fn checked_block_range(&self, offset: u64, len: u64) -> Result<(u64, u64), String> {
        if !offset.is_multiple_of(BLOCK_U64) {
            return Err(format!("IO: offset {offset} is not a multiple of BLOCK"));
        }
        if !len.is_multiple_of(BLOCK_U64) {
            return Err(format!("IO: length {len} is not a multiple of BLOCK"));
        }
        if len == 0 {
            return Err(format!("IO: empty range at offset {offset}"));
        }
        match offset.checked_add(len) {
            Some(end) if end <= self.size => Ok((block_of(offset), block_of(end))),
            _ => Err(format!(
                "IO: range at offset {offset}, length {len} goes past the file size {}",
                self.size
            )),
        }
    }

    /// Submits a write. Checks alignment and the file bounds (error `IO:`), then INV-10
    /// (error `INV-10:`); on error the disk is unchanged. On success every block of the
    /// range from `SEG_BASE` on is marked at once; blocks below `SEG_BASE` never are.
    /// The data becomes visible to reads at [`SimDisk::complete_write`].
    pub fn submit_write(&mut self, offset: u64, data: &[u8]) -> Result<WriteToken, String> {
        let len = u64::try_from(data.len())
            .map_err(|_| format!("IO: write of {} bytes is too long", data.len()))?;
        let (first, end) = self.checked_block_range(offset, len)?;
        // First block of the range that INV-10 covers; equal to `end` when none is.
        let seg_first = first.max(block_of(SEG_BASE)).min(end);
        if let Some(&marked) = self.marks.range(seg_first..end).next() {
            return Err(format!(
                "INV-10: block at offset {} was already submitted for writing in this run",
                marked * BLOCK_U64
            ));
        }

        let id = self.next_write;
        self.next_write += 1;
        let blocks: Vec<Option<Box<[u8]>>> = data
            .chunks(BLOCK_USIZE)
            .map(|c| Some(Box::<[u8]>::from(c)))
            .collect();
        let live = blocks.len();
        for b in first..end {
            self.touching.entry(b).or_default().push(id);
            if b >= seg_first {
                self.marks.insert(b);
            }
        }
        self.pending.insert(
            id,
            PendingWrite {
                first_block: first,
                blocks,
                live,
                done_seq: None,
            },
        );
        Ok(WriteToken { disk: self.id, id })
    }

    /// Completes a write: from now on reads see its data.
    ///
    /// # Panics
    ///
    /// Panics on a token of another disk, a token this disk never issued, a token
    /// already completed, or a token issued before the last crash (programming errors).
    pub fn complete_write(&mut self, token: WriteToken) {
        let WriteToken { disk, id } = token;
        assert!(
            disk == self.id,
            "WriteToken from another SimDisk: disk {disk}, this disk {}",
            self.id
        );
        assert!(id < self.next_write, "unknown WriteToken {id}");
        assert!(
            id >= self.run_first_write,
            "WriteToken from before the last crash: {id}"
        );
        let w = self
            .pending
            .get_mut(&id)
            .filter(|w| w.done_seq.is_none())
            .unwrap_or_else(|| panic!("WriteToken already used: {id}"));
        if w.is_empty() {
            // Trimmed whole before it completed: nothing left to read or make durable.
            self.pending.remove(&id);
            return;
        }
        let seq = self.next_done;
        self.next_done += 1;
        w.done_seq = Some(seq);
        self.completed.insert(seq, id);
    }

    /// Submits a sync. It covers every write completed before this call.
    pub fn submit_sync(&mut self) -> SyncToken {
        let id = self.next_sync;
        self.next_sync += 1;
        self.syncs.insert(id, self.next_done);
        SyncToken { disk: self.id, id }
    }

    /// Completes a sync: makes durable every write completed before the matching
    /// [`SimDisk::submit_sync`].
    ///
    /// # Panics
    ///
    /// Panics on a token of another disk, a token this disk never issued, a token
    /// already completed, or a token issued before the last crash (programming errors).
    pub fn complete_sync(&mut self, token: SyncToken) {
        let SyncToken { disk, id } = token;
        assert!(
            disk == self.id,
            "SyncToken from another SimDisk: disk {disk}, this disk {}",
            self.id
        );
        assert!(id < self.next_sync, "unknown SyncToken {id}");
        assert!(
            id >= self.run_first_sync,
            "SyncToken from before the last crash: {id}"
        );
        let snapshot = self
            .syncs
            .remove(&id)
            .unwrap_or_else(|| panic!("SyncToken already used: {id}"));
        // Completed in any order, but moved into `stable` in submission order (write ids
        // grow with submission), so where covered writes overlap the latest submitted wins.
        let covered: BTreeSet<u64> = self.completed.range(..snapshot).map(|(_, &w)| w).collect();
        self.make_durable(&covered);
    }

    /// Moves the pending writes `ids` into `stable` and stops tracking them.
    ///
    /// They are applied in submission order (a `BTreeSet` iterates write ids, which grow
    /// with submission), so where they overlap the latest submitted wins. Each touched
    /// block is then cleaned with one pass over its list, so the cost stays linear in
    /// the blocks written even when many covered writes overlap.
    ///
    /// Other pending writes are left alone, earlier ones included: reads still overlay
    /// `stable` with every completed pending write in submission order, and a crash
    /// still gives each pending write its fate on top of `stable`.
    fn make_durable(&mut self, ids: &BTreeSet<u64>) {
        let mut touched = BTreeSet::new();
        for id in ids {
            let Some(w) = self.pending.remove(id) else {
                continue;
            };
            if let Some(seq) = w.done_seq {
                self.completed.remove(&seq);
            }
            for (b, bytes) in (w.first_block..).zip(w.blocks) {
                // A trimmed block is neither listed in `touching` nor applied.
                if let Some(bytes) = bytes {
                    self.stable.insert(b, bytes);
                    touched.insert(b);
                }
            }
        }
        for b in touched {
            if let Some(list) = self.touching.get_mut(&b) {
                list.retain(|x| !ids.contains(x));
                if list.is_empty() {
                    self.touching.remove(&b);
                }
            }
        }
    }

    /// The bytes of block `b` as reads see them: the last completed pending write that
    /// holds the block, else `stable`; `None` means zeros.
    fn visible_block(&self, b: u64) -> Option<&[u8]> {
        if let Some(ids) = self.touching.get(&b) {
            for id in ids.iter().rev() {
                let Some(w) = self.pending.get(id) else {
                    continue;
                };
                if w.done_seq.is_some() {
                    if let Some(bytes) = w.block(b) {
                        return Some(bytes);
                    }
                }
            }
        }
        self.stable.get(&b).map(|bytes| &bytes[..])
    }

    /// Bytes of `[offset, offset + len)` as reads see them. Any range inside the file.
    fn read_range(&self, offset: u64, len: u64) -> Vec<u8> {
        let end = offset
            .checked_add(len)
            .filter(|&end| end <= self.size)
            .unwrap_or_else(|| {
                panic!(
                    "read at offset {offset}, length {len} is outside the file of {} bytes",
                    self.size
                )
            });
        // The range is inside the file, whose size fits in memory in a simulation.
        let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
        let mut pos = offset;
        while pos < end {
            let b = block_of(pos);
            let in_block = (pos % BLOCK_U64) as usize;
            let take = (BLOCK_U64 - pos % BLOCK_U64).min(end - pos);
            let take_usize = take as usize;
            match self.visible_block(b) {
                Some(bytes) => out.extend_from_slice(&bytes[in_block..in_block + take_usize]),
                None => out.resize(out.len() + take_usize, 0),
            }
            pos += take;
        }
        out
    }

    /// `stable` overlaid with the completed writes, in submission order. Any range inside
    /// the file; alignment is checked by the caller with [`SimDisk::check_range`].
    ///
    /// # Panics
    ///
    /// Panics if the range goes past the end of the file.
    pub fn read(&self, offset: u64, len: u32) -> Vec<u8> {
        self.read_range(offset, u64::from(len))
    }

    /// Discards a range: it reads as zeros and is durable at once, the parts of pending
    /// writes inside it are dropped, and its INV-10 marks are removed. Nothing else is
    /// made durable.
    ///
    /// # Panics
    ///
    /// Panics when [`SimDisk::check_range`] rejects the range (a programming error).
    pub fn trim(&mut self, offset: u64, len: u64) {
        let (first, end) = self
            .checked_block_range(offset, len)
            .unwrap_or_else(|e| panic!("trim: {e}"));
        let zeroed: Vec<u64> = self.stable.range(first..end).map(|(&b, _)| b).collect();
        for b in zeroed {
            self.stable.remove(&b);
        }
        let touched: Vec<u64> = self.touching.range(first..end).map(|(&b, _)| b).collect();
        let mut emptied = BTreeSet::new();
        for b in touched {
            for id in self.touching.remove(&b).unwrap_or_default() {
                if let Some(w) = self.pending.get_mut(&id) {
                    w.drop_block(b);
                    if w.is_empty() {
                        emptied.insert(id);
                    }
                }
            }
        }
        // A completed write with nothing left can no longer be read, made durable or
        // completed again: forget it, so trims keep memory bounded. A write that is only
        // submitted stays, without its data, until `complete_write`, which then forgets it.
        for id in emptied {
            let Some(w) = self.pending.get_mut(&id) else {
                continue;
            };
            match w.done_seq {
                Some(seq) => {
                    self.pending.remove(&id);
                    self.completed.remove(&seq);
                }
                // Keep only what token validation needs: the entry itself, no data.
                None => w.blocks = Vec::new(),
            }
        }
        let unmarked: Vec<u64> = self.marks.range(first..end).copied().collect();
        for b in unmarked {
            self.marks.remove(&b);
        }
    }

    /// A `Trim` that has no effect (`docs/sim.md` section 3): removes the INV-10 marks of
    /// the range and nothing else. Contents and pending writes stay as they are.
    ///
    /// # Panics
    ///
    /// Panics when [`SimDisk::check_range`] rejects the range (a programming error).
    pub fn trim_noop(&mut self, offset: u64, len: u64) {
        let (first, end) = self
            .checked_block_range(offset, len)
            .unwrap_or_else(|e| panic!("trim_noop: {e}"));
        let unmarked: Vec<u64> = self.marks.range(first..end).copied().collect();
        for b in unmarked {
            self.marks.remove(&b);
        }
    }

    /// Simulates a power loss. Pending writes, in submission order, each draw a fate
    /// from `rng` and `profile`: lost, torn prefix (a prefix of whole 512-byte pieces,
    /// at least one piece and shorter than the write), torn with holes (each 512-byte
    /// piece applied with probability one half), or applied whole. A write whose bytes
    /// are all trimmed draws no fate. Then the pending
    /// writes, the pending syncs and every INV-10 mark are gone, and every token issued
    /// so far becomes invalid.
    ///
    /// # Panics
    ///
    /// Panics if the three percentages of `profile` add up to over 100.
    pub fn crash(&mut self, rng: &mut Rng, profile: &CrashProfile) -> CrashFates {
        assert!(
            profile.total() <= PCT_TOTAL,
            "CrashProfile adds up to over 100: {profile:?}"
        );
        let pending = std::mem::take(&mut self.pending);
        // A write with no bytes left (trimmed whole, still waiting for its completion)
        // has nothing to decide: it draws nothing, so the random numbers used depend
        // only on the writes that still hold bytes.
        let mut fates = CrashFates::default();
        for w in pending.values().filter(|w| !w.is_empty()) {
            // Every write holds at least one block, so at least TEARS_PER_BLOCK pieces.
            let pieces = w.blocks.len() * TEARS_PER_BLOCK;
            match profile.draw(rng) {
                Fate::Lose => fates.lost += 1,
                Fate::Apply => {
                    fates.applied += 1;
                    (0..pieces).for_each(|p| self.apply_piece(w, p));
                }
                Fate::TornPrefix => {
                    fates.torn_prefix += 1;
                    // Prefix of 1 to pieces - 1 pieces.
                    let span = (pieces - 1) as u64;
                    let kept = 1 + rng.below(span) as usize;
                    (0..kept).for_each(|p| self.apply_piece(w, p));
                }
                Fate::TornHoles => {
                    fates.torn_holes += 1;
                    for p in 0..pieces {
                        if rng.chance(HOLE_APPLY_NUM, HOLE_APPLY_DEN) {
                            self.apply_piece(w, p);
                        }
                    }
                }
            }
        }
        self.touching.clear();
        self.completed.clear();
        self.syncs.clear();
        self.marks.clear();
        self.run_first_write = self.next_write;
        self.run_first_sync = self.next_sync;
        fates
    }

    /// Copies piece `piece` (512 bytes) of `w` into `stable`, unless its block was dropped.
    fn apply_piece(&mut self, w: &PendingWrite, piece: usize) {
        let i = piece / TEARS_PER_BLOCK;
        let Some(Some(bytes)) = w.blocks.get(i) else {
            return;
        };
        let at = (piece % TEARS_PER_BLOCK) * TEAR_UNIT;
        let b = w.first_block + i as u64;
        let dst = self
            .stable
            .entry(b)
            .or_insert_with(|| vec![0u8; BLOCK_USIZE].into_boxed_slice());
        dst[at..at + TEAR_UNIT].copy_from_slice(&bytes[at..at + TEAR_UNIT]);
    }

    /// Writes `data` straight into `stable` at `offset`: no alignment check, no INV-10
    /// check or mark, no pending write. Only tests use it, to build a corrupt disk.
    ///
    /// # Panics
    ///
    /// Panics if the range goes past the end of the file.
    pub fn poke(&mut self, offset: u64, data: &[u8]) {
        let end = u64::try_from(data.len())
            .ok()
            .and_then(|len| offset.checked_add(len))
            .filter(|&end| end <= self.size)
            .unwrap_or_else(|| {
                panic!(
                    "poke at offset {offset}, length {} is outside the file of {} bytes",
                    data.len(),
                    self.size
                )
            });
        let mut pos = offset;
        let mut src = data;
        while pos < end {
            let in_block = (pos % BLOCK_U64) as usize;
            let take = (BLOCK_USIZE - in_block).min(src.len());
            let dst = self
                .stable
                .entry(block_of(pos))
                .or_insert_with(|| vec![0u8; BLOCK_USIZE].into_boxed_slice());
            dst[in_block..in_block + take].copy_from_slice(&src[..take]);
            src = &src[take..];
            pos += take as u64;
        }
    }
}

impl DiskView for SimDisk {
    /// Same as [`SimDisk::read`]: any range inside the file, no alignment needed.
    fn read_at(&self, offset: u64, len: usize) -> Vec<u8> {
        let len = u64::try_from(len).unwrap_or(u64::MAX);
        self.read_range(offset, len)
    }

    /// True when no pending write (submitted or completed) touches the range.
    fn is_stable(&self, offset: u64, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        let len = u64::try_from(len).unwrap_or(u64::MAX);
        let first = block_of(offset);
        let last = block_of(offset.saturating_add(len - 1));
        self.touching.range(first..=last).next().is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emberkv_core::consts::{BLOCK, SEG_BASE};

    /// `BLOCK` as a file offset and as a buffer length.
    const B: u64 = BLOCK as u64;
    const BU: usize = BLOCK as usize;
    /// First block of the segment area.
    const SEG: u64 = SEG_BASE;
    /// Test disk: the superblock area plus 64 blocks of segment area.
    const DISK: u64 = SEG_BASE + 64 * B;
    /// Bytes of a tear unit (one 512-byte piece).
    const PIECE: usize = 512;
    /// Pieces in one block.
    const PIECES_PER_BLOCK: usize = BU / PIECE;

    const LOSE_ALL: CrashProfile = CrashProfile {
        lose_pct: 100,
        torn_pct: 0,
        holes_pct: 0,
    };
    const TORN_ALL: CrashProfile = CrashProfile {
        lose_pct: 0,
        torn_pct: 100,
        holes_pct: 0,
    };
    const HOLES_ALL: CrashProfile = CrashProfile {
        lose_pct: 0,
        torn_pct: 0,
        holes_pct: 100,
    };
    const APPLY_ALL: CrashProfile = CrashProfile {
        lose_pct: 0,
        torn_pct: 0,
        holes_pct: 0,
    };

    const OLD: u8 = 0xAA;
    const NEW: u8 = 0x55;

    fn disk() -> SimDisk {
        SimDisk::new(DISK)
    }

    fn fill(blocks: usize, v: u8) -> Vec<u8> {
        vec![v; blocks * BU]
    }

    fn read_blocks(d: &SimDisk, offset: u64, blocks: usize) -> Vec<u8> {
        d.read(offset, u32::try_from(blocks * BU).unwrap())
    }

    fn all(buf: &[u8], v: u8) -> bool {
        buf.iter().all(|&b| b == v)
    }

    /// Submits, completes and syncs one write.
    fn durable_write(d: &mut SimDisk, offset: u64, data: &[u8]) {
        let t = d.submit_write(offset, data).unwrap();
        d.complete_write(t);
        let s = d.submit_sync();
        d.complete_sync(s);
    }

    /// Submits and completes one write, without a sync.
    fn completed_write(d: &mut SimDisk, offset: u64, data: &[u8]) {
        let t = d.submit_write(offset, data).unwrap();
        d.complete_write(t);
    }

    /// For each 512-byte piece: `Some(true)` all `NEW`, `Some(false)` all `OLD`, `None` mixed.
    fn pieces(buf: &[u8]) -> Vec<Option<bool>> {
        buf.chunks(PIECE)
            .map(|c| {
                if all(c, NEW) {
                    Some(true)
                } else if all(c, OLD) {
                    Some(false)
                } else {
                    None
                }
            })
            .collect()
    }

    /// True when the new pieces form a prefix (possibly empty or full).
    fn is_prefix(p: &[bool]) -> bool {
        let n = p.iter().take_while(|&&x| x).count();
        p[n..].iter().all(|&x| !x)
    }

    // Acceptance 1: a submitted write is invisible until complete_write.
    #[test]
    fn ac1_write_visible_only_after_complete() {
        let mut d = disk();
        d.poke(SEG, &fill(2, OLD));
        let t = d.submit_write(SEG, &fill(2, NEW)).unwrap();
        assert!(all(&read_blocks(&d, SEG, 2), OLD));
        d.complete_write(t);
        assert!(all(&read_blocks(&d, SEG, 2), NEW));

        // Same below SEG_BASE, over never-written (zero) bytes.
        let t = d.submit_write(0, &fill(1, NEW)).unwrap();
        assert!(all(&read_blocks(&d, 0, 1), 0));
        d.complete_write(t);
        assert!(all(&read_blocks(&d, 0, 1), NEW));
    }

    // Acceptance 2: a completed but unsynced write is lost by a crash with lose_pct = 100.
    #[test]
    fn ac2_completed_unsynced_write_lost_on_crash() {
        let mut d = disk();
        // Old data that is durable through a real sync, then overwritten (superblock area).
        durable_write(&mut d, 0, &fill(1, OLD));
        completed_write(&mut d, 0, &fill(1, NEW));
        d.poke(SEG, &fill(2, OLD));
        completed_write(&mut d, SEG, &fill(2, NEW));
        // A write over never-written bytes.
        completed_write(&mut d, SEG + 8 * B, &fill(1, NEW));
        assert!(all(&read_blocks(&d, SEG, 2), NEW));
        assert!(all(&read_blocks(&d, 0, 1), NEW));

        d.crash(&mut Rng::new(1), &LOSE_ALL);
        assert!(all(&read_blocks(&d, SEG, 2), OLD));
        assert!(all(&read_blocks(&d, 0, 1), OLD));
        assert!(all(&read_blocks(&d, SEG + 8 * B, 1), 0));
    }

    // Acceptance 3: a sync covers only the writes completed before it was submitted.
    #[test]
    fn ac3_sync_covers_writes_completed_before_submit() {
        let mut d = disk();
        let first = SEG;
        let second = SEG + B;
        let in_flight = SEG + 2 * B;
        completed_write(&mut d, first, &fill(1, NEW));
        // Submitted before the sync but completed after it.
        let t = d.submit_write(in_flight, &fill(1, NEW)).unwrap();
        let s = d.submit_sync();
        completed_write(&mut d, second, &fill(1, NEW));
        d.complete_write(t);
        d.complete_sync(s);

        assert!(d.is_stable(first, BU));
        assert!(!d.is_stable(second, BU));
        assert!(!d.is_stable(in_flight, BU));

        d.crash(&mut Rng::new(3), &LOSE_ALL);
        assert!(all(&read_blocks(&d, first, 1), NEW));
        assert!(all(&read_blocks(&d, second, 1), 0));
        assert!(all(&read_blocks(&d, in_flight, 1), 0));
    }

    // Acceptance 4: torn_pct = 100 applies a prefix of whole 512-byte pieces, at least
    // one piece and shorter than the write.
    #[test]
    fn ac4_torn_prefix() {
        let blocks = 4;
        let len = blocks * BU;
        let mut shortest = usize::MAX;
        let mut longest = 0;
        for seed in 0..200 {
            let mut d = disk();
            d.poke(SEG, &fill(blocks, OLD));
            let t = d.submit_write(SEG, &fill(blocks, NEW)).unwrap();
            if seed % 2 == 0 {
                d.complete_write(t);
            }
            d.crash(&mut Rng::new(seed), &TORN_ALL);
            let buf = read_blocks(&d, SEG, blocks);
            let applied = buf.iter().take_while(|&&b| b == NEW).count();
            assert!(all(&buf[applied..], OLD), "seed {seed}: not a prefix");
            assert_eq!(applied % PIECE, 0, "seed {seed}");
            assert!(applied >= PIECE, "seed {seed}: empty prefix");
            assert!(applied < len, "seed {seed}: whole write applied");
            shortest = shortest.min(applied);
            longest = longest.max(applied);
        }
        // Both ends of the allowed range occur.
        assert_eq!(shortest, PIECE);
        assert_eq!(longest, len - PIECE);
    }

    // Acceptance 5: holes_pct = 100 applies each 512-byte piece whole or not at all, and
    // over 100 seeds at least one result is not a prefix.
    #[test]
    fn ac5_holes() {
        let blocks = 16;
        let mut non_prefix = 0;
        let mut applied = 0;
        let mut total = 0;
        let mut split_pairs = 0;
        let mut by_position = [0usize; PIECES_PER_BLOCK];
        let mut by_piece = vec![0usize; blocks * PIECES_PER_BLOCK];
        for seed in 0..100 {
            let mut d = disk();
            d.poke(SEG, &fill(blocks, OLD));
            completed_write(&mut d, SEG, &fill(blocks, NEW));
            d.crash(&mut Rng::new(seed), &HOLES_ALL);
            let p: Vec<bool> = pieces(&read_blocks(&d, SEG, blocks))
                .into_iter()
                .map(|x| x.unwrap_or_else(|| panic!("seed {seed}: mixed piece")))
                .collect();
            if !is_prefix(&p) {
                non_prefix += 1;
            }
            applied += p.iter().filter(|&&x| x).count();
            total += p.len();
            // Pieces are decided one by one, not in larger units.
            split_pairs += p.chunks(2).filter(|pair| pair[0] != pair[1]).count();
            for (i, &x) in p.iter().enumerate() {
                if x {
                    by_position[i % PIECES_PER_BLOCK] += 1;
                    by_piece[i] += 1;
                }
            }
        }
        // Each single piece of the write, (block, position) by (block, position), is
        // applied with probability one half too, so a bias confined to one block (the
        // first, say) shows: 100 samples per piece, mean 50, standard deviation 5;
        // accept 4.5 standard deviations, [28, 72].
        let seeds = total / by_piece.len();
        assert_eq!(seeds, 100);
        let piece_tolerance = seeds.isqrt() * 9 / 4;
        for (i, &count) in by_piece.iter().enumerate() {
            assert!(
                (seeds / 2 - piece_tolerance..=seeds / 2 + piece_tolerance).contains(&count),
                "block {} position {}: {count} of {seeds}",
                i / PIECES_PER_BLOCK,
                i % PIECES_PER_BLOCK
            );
        }
        // The same probability holds at each of the 8 positions of a piece in a block:
        // 1600 samples per position, mean 800, standard deviation 20; accept 4.5
        // standard deviations, [710, 890].
        let per_position = total / PIECES_PER_BLOCK;
        assert_eq!(per_position, 1600);
        let pos_tolerance = per_position.isqrt() * 9 / 4;
        for (pos, &count) in by_position.iter().enumerate() {
            assert!(
                (per_position / 2 - pos_tolerance..=per_position / 2 + pos_tolerance)
                    .contains(&count),
                "position {pos}: {count} of {per_position}"
            );
        }
        assert!(non_prefix > 0);
        assert!(split_pairs > 0);
        // Each piece is applied with probability one half. With n = 12 800 pieces the
        // count is binomial with mean n/2 and standard deviation sqrt(n)/2 (about 57):
        // accept 4.5 standard deviations around the mean, [6146, 6654]. A probability
        // of 4/9 or 5/9 would put the mean about 8 standard deviations outside.
        assert_eq!(total, 12_800);
        let tolerance = total.isqrt() * 9 / 4;
        assert!(
            (total / 2 - tolerance..=total / 2 + tolerance).contains(&applied),
            "{applied} of {total}"
        );
    }

    // Acceptance 6: a submitted, not completed write also gets a fate.
    #[test]
    fn ac6_submitted_write_gets_a_fate() {
        let mut d = disk();
        let _t = d.submit_write(SEG, &fill(2, NEW)).unwrap();
        assert!(all(&read_blocks(&d, SEG, 2), 0));
        d.crash(&mut Rng::new(6), &APPLY_ALL);
        assert!(all(&read_blocks(&d, SEG, 2), NEW));
        assert!(d.is_stable(SEG, 2 * BU));

        let mut d = disk();
        let _t = d.submit_write(SEG, &fill(2, NEW)).unwrap();
        d.crash(&mut Rng::new(6), &LOSE_ALL);
        assert!(all(&read_blocks(&d, SEG, 2), 0));
    }

    // Acceptance 7: misaligned or out-of-file writes fail with "IO:" and leave the disk unchanged.
    #[test]
    fn ac7_submit_write_io_errors() {
        let mut d = disk();
        d.poke(SEG, &fill(1, OLD));
        let top = u64::MAX / B * B;
        let bad: [(u64, usize); 9] = [
            (SEG + 1, BU),
            (SEG + 512, BU),
            (SEG, BU - 1),
            (SEG, BU + PIECE),
            (SEG, 0),
            (DISK - B, 2 * BU),
            (DISK, BU),
            (top, BU),
            (top - B, 2 * BU),
        ];
        for (offset, len) in bad {
            let err = d.submit_write(offset, &vec![NEW; len]).unwrap_err();
            assert!(err.starts_with("IO:"), "({offset}, {len}): {err}");
        }
        // Nothing changed: same bytes, nothing pending, no INV-10 marks.
        assert!(all(&read_blocks(&d, SEG, 1), OLD));
        assert!(all(&read_blocks(&d, SEG + B, 63), 0));
        assert!(d.is_stable(0, usize::try_from(DISK).unwrap()));
        d.submit_write(SEG, &fill(1, NEW)).unwrap();
        // The last block of the file is accepted.
        d.submit_write(DISK - B, &fill(1, NEW)).unwrap();
    }

    // Acceptance 7: check_range fails with "IO:" on the same conditions, and on len = 0.
    #[test]
    fn ac7_check_range() {
        let d = disk();
        let top = u64::MAX / B * B;
        let bad = [
            (SEG + 1, B),
            (SEG, B + 1),
            (SEG, B - 1),
            (SEG, 0),
            (DISK - B, 2 * B),
            (DISK, B),
            (top, B),
            (B, top),
        ];
        for (offset, len) in bad {
            let err = d.check_range(offset, len).unwrap_err();
            assert!(err.starts_with("IO:"), "({offset}, {len}): {err}");
        }
        for (offset, len) in [(0, B), (DISK - B, B), (0, DISK), (SEG, 3 * B)] {
            assert_eq!(d.check_range(offset, len), Ok(()), "({offset}, {len})");
        }
    }

    // Acceptance 8: a second write to a submitted block from SEG_BASE fails with "INV-10:".
    #[test]
    fn ac8_inv10_rejects_second_write() {
        let mut d = disk();
        // Marked at submission, before completion.
        let _t = d.submit_write(SEG, &fill(1, NEW)).unwrap();
        let err = d.submit_write(SEG, &fill(1, OLD)).unwrap_err();
        assert!(err.starts_with("INV-10:"), "{err}");

        // A partial overlap is rejected too, and the rejected write marks nothing.
        let _t = d.submit_write(SEG + 4 * B, &fill(2, NEW)).unwrap();
        let err = d.submit_write(SEG + 3 * B, &fill(2, OLD)).unwrap_err();
        assert!(err.starts_with("INV-10:"), "{err}");
        let err = d.submit_write(SEG + 5 * B, &fill(1, OLD)).unwrap_err();
        assert!(err.starts_with("INV-10:"), "{err}");
        assert!(all(&read_blocks(&d, SEG + 3 * B, 1), 0));
        assert!(d.is_stable(SEG + 3 * B, BU));
        let _t = d.submit_write(SEG + 3 * B, &fill(1, OLD)).unwrap();

        // The mark stays after the write is durable, for the rest of the run.
        durable_write(&mut d, SEG + 10 * B, &fill(1, NEW));
        let err = d.submit_write(SEG + 10 * B, &fill(1, OLD)).unwrap_err();
        assert!(err.starts_with("INV-10:"), "{err}");
        assert!(all(&read_blocks(&d, SEG + 10 * B, 1), NEW));
    }

    // Acceptance 8: below SEG_BASE the same block may be submitted again.
    #[test]
    fn ac8_inv10_superblock_area_is_free() {
        let mut d = disk();
        for offset in [0, B, SEG - B] {
            let a = d.submit_write(offset, &fill(1, OLD)).unwrap();
            let b = d.submit_write(offset, &fill(1, NEW)).unwrap();
            d.complete_write(a);
            d.complete_write(b);
        }
        // A write that crosses SEG_BASE marks only its blocks from SEG_BASE.
        d.submit_write(SEG - B, &fill(2, OLD)).unwrap();
        d.submit_write(SEG - B, &fill(1, NEW)).unwrap();
        let err = d.submit_write(SEG, &fill(1, NEW)).unwrap_err();
        assert!(err.starts_with("INV-10:"), "{err}");
    }

    // Acceptance 8: trim removes the marks of its range only.
    #[test]
    fn ac8_inv10_cleared_by_trim() {
        let mut d = disk();
        completed_write(&mut d, SEG, &fill(2, NEW));
        d.trim(SEG, B);
        d.submit_write(SEG, &fill(1, OLD)).unwrap();
        let err = d.submit_write(SEG + B, &fill(1, OLD)).unwrap_err();
        assert!(err.starts_with("INV-10:"), "{err}");
    }

    // T-3.5 acceptance 6: `trim_noop` on a written, durable range: reads still see the
    // old data, the range can be written again, and nothing but the marks of the range
    // changed.
    #[test]
    fn trim_noop_keeps_the_data_and_unmarks_the_range() {
        let mut d = disk();
        durable_write(&mut d, SEG, &fill(2, NEW));
        assert!(d.submit_write(SEG, &fill(1, OLD)).is_err());
        d.trim_noop(SEG, B);
        assert_eq!(d.read(SEG, 2 * BU as u32), fill(2, NEW));
        // The first block takes a new write; the second still carries its mark.
        let t = d
            .submit_write(SEG, &fill(1, OLD))
            .expect("unmarked by trim_noop");
        let err = d.submit_write(SEG + B, &fill(1, OLD)).unwrap_err();
        assert!(err.starts_with("INV-10:"), "{err}");
        // The new write is an ordinary pending write; a crash that loses it leaves the old data.
        d.complete_write(t);
        assert_eq!(d.read(SEG, BU as u32), fill(1, OLD));
        d.crash(&mut Rng::new(3), &LOSE_ALL);
        assert_eq!(d.read(SEG, 2 * BU as u32), fill(2, NEW));
    }

    // `trim_noop` neither drops nor completes pending writes, and makes nothing durable.
    #[test]
    fn trim_noop_leaves_pending_writes_alone() {
        let mut d = disk();
        let t = d.submit_write(SEG, &fill(1, NEW)).unwrap();
        d.trim_noop(SEG, B);
        assert!(!d.is_stable(SEG, BU));
        d.complete_write(t);
        assert_eq!(d.read(SEG, BU as u32), fill(1, NEW));
        // Still pending: a crash that loses everything loses it.
        d.crash(&mut Rng::new(4), &LOSE_ALL);
        assert_eq!(d.read(SEG, BU as u32), vec![0; BU]);
    }

    #[test]
    #[should_panic(expected = "IO:")]
    fn trim_noop_misaligned_panics() {
        disk().trim_noop(SEG + 512, B);
    }

    // Acceptance 8: a crash removes every mark.
    #[test]
    fn ac8_inv10_cleared_by_crash() {
        let mut d = disk();
        durable_write(&mut d, SEG, &fill(1, NEW));
        let _t = d.submit_write(SEG + B, &fill(1, NEW)).unwrap();
        d.crash(&mut Rng::new(8), &LOSE_ALL);
        d.submit_write(SEG, &fill(1, OLD)).unwrap();
        d.submit_write(SEG + B, &fill(1, OLD)).unwrap();
    }

    // Acceptance 9: trim reads zero at once and stays zero after a crash; it makes no
    // other write durable.
    #[test]
    fn ac9_trim() {
        let mut d = disk();
        durable_write(&mut d, SEG, &fill(2, OLD));
        completed_write(&mut d, SEG + 2 * B, &fill(1, NEW));
        let outside = SEG + 10 * B;
        completed_write(&mut d, outside, &fill(1, NEW));

        d.trim(SEG, 3 * B);
        assert!(all(&read_blocks(&d, SEG, 3), 0));
        assert!(all(&read_blocks(&d, outside, 1), NEW));
        assert!(!d.is_stable(outside, BU));

        d.crash(&mut Rng::new(9), &LOSE_ALL);
        assert!(all(&read_blocks(&d, SEG, 3), 0));
        assert!(all(&read_blocks(&d, outside, 1), 0));
    }

    // Acceptance 9: the trimmed part of a pending write is dropped, even when the crash
    // would apply the write whole; its token stays valid.
    #[test]
    fn ac9_trim_drops_part_of_pending_write() {
        let mut d = disk();
        let t = d.submit_write(SEG, &fill(3, NEW)).unwrap();
        d.trim(SEG + B, B);
        d.complete_write(t);
        let expect = |d: &SimDisk| {
            assert!(all(&read_blocks(d, SEG, 1), NEW));
            assert!(all(&read_blocks(d, SEG + B, 1), 0));
            assert!(all(&read_blocks(d, SEG + 2 * B, 1), NEW));
        };
        expect(&d);
        assert!(d.is_stable(SEG + B, BU));
        assert!(!d.is_stable(SEG, BU));
        d.crash(&mut Rng::new(9), &APPLY_ALL);
        expect(&d);
    }

    // Acceptance 10: is_stable over pending, synced and trimmed ranges.
    #[test]
    fn ac10_is_stable() {
        let mut d = disk();
        assert!(d.is_stable(0, usize::try_from(DISK).unwrap()));
        let t = d.submit_write(SEG, &fill(1, NEW)).unwrap();
        assert!(!d.is_stable(SEG, BU));
        // Unaligned ranges: touching one byte of the block counts.
        assert!(!d.is_stable(SEG + B - 1, 1));
        assert!(!d.is_stable(SEG - 1, 2));
        assert!(d.is_stable(SEG - 1, 1));
        assert!(d.is_stable(SEG + B, 1));
        assert!(d.is_stable(SEG, 0));
        d.complete_write(t);
        assert!(!d.is_stable(SEG, BU));
        let s = d.submit_sync();
        assert!(!d.is_stable(SEG, BU));
        d.complete_sync(s);
        assert!(d.is_stable(SEG, BU));

        // A sync submitted before the write completed does not cover it.
        let t = d.submit_write(SEG + 2 * B, &fill(1, NEW)).unwrap();
        let s = d.submit_sync();
        d.complete_write(t);
        d.complete_sync(s);
        assert!(!d.is_stable(SEG + 2 * B, BU));
        assert!(!d.is_stable(SEG, 3 * BU));

        // A trimmed range is stable at once.
        d.trim(SEG + 2 * B, B);
        assert!(d.is_stable(SEG + 2 * B, BU));
        assert!(d.is_stable(SEG, 3 * BU));
    }

    /// A fixed sequence of operations followed by a crash drawn from `crash_seed`;
    /// returns the whole disk image.
    fn scripted_run(crash_seed: u64) -> Vec<u8> {
        let mut data_rng = Rng::new(0xD15C);
        let mut d = disk();
        let mut tokens = Vec::new();
        for i in 0..24u64 {
            let mut buf = vec![0u8; 2 * BU];
            data_rng.fill(&mut buf);
            tokens.push(d.submit_write(SEG + 2 * i * B, &buf).unwrap());
            if i % 3 == 0 {
                let mut sb = vec![0u8; BU];
                data_rng.fill(&mut sb);
                completed_write(&mut d, (i % 2) * B, &sb);
            }
        }
        for t in tokens.drain(..).step_by(2) {
            d.complete_write(t);
        }
        let s = d.submit_sync();
        d.complete_sync(s);
        d.trim(SEG + 6 * B, 4 * B);
        d.crash(
            &mut Rng::new(crash_seed),
            &CrashProfile {
                lose_pct: 25,
                torn_pct: 25,
                holes_pct: 25,
            },
        );
        d.read_at(0, usize::try_from(DISK).unwrap())
    }

    // Acceptance 11: same seed and same operations give the same disk after a crash.
    #[test]
    fn ac11_crash_is_deterministic() {
        for seed in [0, 1, 42] {
            assert!(scripted_run(seed) == scripted_run(seed), "seed {seed}");
        }
        // The crash really depends on the seed.
        assert!(scripted_run(1) != scripted_run(2));
    }

    // Acceptance 12: poke on a durable block from SEG_BASE is visible at once, stays
    // stable, and a crash does not change it.
    #[test]
    fn ac12_poke() {
        let mut d = disk();
        durable_write(&mut d, SEG, &fill(1, OLD));
        d.poke(SEG + 100, &[NEW; 10]);
        let expect = |d: &SimDisk| {
            let buf = read_blocks(d, SEG, 1);
            assert!(all(&buf[..100], OLD));
            assert!(all(&buf[100..110], NEW));
            assert!(all(&buf[110..], OLD));
        };
        expect(&d);
        assert!(d.is_stable(SEG, BU));
        d.crash(&mut Rng::new(12), &LOSE_ALL);
        expect(&d);
        d.crash(&mut Rng::new(12), &APPLY_ALL);
        expect(&d);

        // poke neither checks nor sets INV-10 marks.
        let mut d = disk();
        d.poke(SEG + 5 * B, &fill(1, OLD));
        d.submit_write(SEG + 5 * B, &fill(1, NEW)).unwrap();
        d.poke(SEG + 5 * B, &fill(1, OLD));
        assert!(!d.is_stable(SEG + 5 * B, BU));
    }

    // Reads overlay completed writes in submission order, whatever the completion order.
    #[test]
    fn overlay_follows_submission_order() {
        let mut d = disk();
        let a = d.submit_write(0, &fill(1, 0x11)).unwrap();
        let b = d.submit_write(0, &fill(1, 0x22)).unwrap();
        d.complete_write(b);
        assert!(all(&read_blocks(&d, 0, 1), 0x22));
        d.complete_write(a);
        assert!(all(&read_blocks(&d, 0, 1), 0x22));

        let mut d = disk();
        let a = d.submit_write(0, &fill(1, 0x11)).unwrap();
        let _b = d.submit_write(0, &fill(1, 0x22)).unwrap();
        d.complete_write(a);
        assert!(all(&read_blocks(&d, 0, 1), 0x11));
    }

    // A crash applies the pending writes in submission order.
    #[test]
    fn crash_applies_in_submission_order() {
        for complete_first in [false, true] {
            let mut d = disk();
            let a = d.submit_write(0, &fill(1, 0x11)).unwrap();
            let b = d.submit_write(0, &fill(1, 0x22)).unwrap();
            if complete_first {
                d.complete_write(b);
                d.complete_write(a);
            }
            d.crash(&mut Rng::new(5), &APPLY_ALL);
            assert!(all(&read_blocks(&d, 0, 1), 0x22));
        }
    }

    /// The review case: A (`0x11`) then B (`0x22`) submitted to block 0; B completes, a
    /// sync is submitted, A completes when `complete_a`, then the sync completes. Only B
    /// is durable; A is still pending.
    fn only_later_write_durable(complete_a: bool) -> SimDisk {
        let mut d = disk();
        let a = d.submit_write(0, &fill(1, 0x11)).unwrap();
        let b = d.submit_write(0, &fill(1, 0x22)).unwrap();
        d.complete_write(b);
        let s = d.submit_sync();
        if complete_a {
            d.complete_write(a);
        }
        d.complete_sync(s);
        d
    }

    // Reads are `stable` (now B) overlaid with the completed pending writes (A), so they
    // show A; a crash that applies A whole puts A on top of B.
    #[test]
    fn completed_earlier_write_overlays_later_durable_write() {
        let mut d = only_later_write_durable(true);
        assert!(all(&read_blocks(&d, 0, 1), 0x11));
        assert!(all(&d.read_at(0, BU), 0x11));
        assert!(!d.is_stable(0, BU));
        d.crash(&mut Rng::new(7), &APPLY_ALL);
        assert!(all(&read_blocks(&d, 0, 1), 0x11));
        assert!(d.is_stable(0, BU));
    }

    // Before A completes, reads show the durable B; A's crash fate still lands on B.
    #[test]
    fn earlier_pending_write_gets_its_fate_over_later_durable_write() {
        for complete_a in [false, true] {
            let before = if complete_a { 0x11 } else { 0x22 };
            let d = only_later_write_durable(complete_a);
            assert!(all(&read_blocks(&d, 0, 1), before));

            let mut d = only_later_write_durable(complete_a);
            d.crash(&mut Rng::new(7), &LOSE_ALL);
            assert!(all(&read_blocks(&d, 0, 1), 0x22), "lose, {complete_a}");

            let mut d = only_later_write_durable(complete_a);
            d.crash(&mut Rng::new(7), &APPLY_ALL);
            assert!(all(&read_blocks(&d, 0, 1), 0x11), "apply, {complete_a}");

            for seed in 0..20 {
                let mut d = only_later_write_durable(complete_a);
                d.crash(&mut Rng::new(seed), &TORN_ALL);
                let buf = read_blocks(&d, 0, 1);
                let torn = buf.iter().take_while(|&&x| x == 0x11).count();
                assert!(all(&buf[torn..], 0x22), "torn, seed {seed}");
                assert!(
                    torn % PIECE == 0 && (PIECE..BU).contains(&torn),
                    "seed {seed}"
                );

                let mut d = only_later_write_durable(complete_a);
                d.crash(&mut Rng::new(seed), &HOLES_ALL);
                for c in read_blocks(&d, 0, 1).chunks(PIECE) {
                    assert!(all(c, 0x11) || all(c, 0x22), "holes, seed {seed}");
                }
            }
        }
    }

    // A later sync that covers A makes A the durable content.
    #[test]
    fn sync_of_earlier_write_after_later_one_leaves_earlier_bytes() {
        let mut d = only_later_write_durable(true);
        let s = d.submit_sync();
        d.complete_sync(s);
        assert!(d.is_stable(0, BU));
        assert!(all(&read_blocks(&d, 0, 1), 0x11));
        d.crash(&mut Rng::new(7), &LOSE_ALL);
        assert!(all(&read_blocks(&d, 0, 1), 0x11));
    }

    // The mirror case: A durable, B completed and pending. Reads show B; losing B leaves A.
    #[test]
    fn completed_later_write_overlays_earlier_durable_write() {
        let mut d = disk();
        let a = d.submit_write(0, &fill(1, 0x11)).unwrap();
        let b = d.submit_write(0, &fill(1, 0x22)).unwrap();
        d.complete_write(a);
        let s = d.submit_sync();
        d.complete_write(b);
        d.complete_sync(s);
        assert!(all(&read_blocks(&d, 0, 1), 0x22));
        assert!(!d.is_stable(0, BU));
        d.crash(&mut Rng::new(7), &LOSE_ALL);
        assert!(all(&read_blocks(&d, 0, 1), 0x11));
    }

    // Each fate is drawn with its profile percentage.
    #[test]
    fn crash_fate_follows_profile() {
        let writes = 1000u64;
        let blocks = 2usize;
        let mut d = SimDisk::new(SEG_BASE + writes * 2 * B);
        let mut tokens = Vec::new();
        for i in 0..writes {
            tokens.push(d.submit_write(SEG + i * 2 * B, &fill(blocks, NEW)).unwrap());
        }
        for t in tokens.into_iter().step_by(2) {
            d.complete_write(t);
        }
        let profile = CrashProfile {
            lose_pct: 10,
            torn_pct: 20,
            holes_pct: 30,
        };
        d.crash(&mut Rng::new(11), &profile);
        let (mut lost, mut torn, mut holes, mut applied) = (0, 0, 0, 0);
        for i in 0..writes {
            let buf = read_blocks(&d, SEG + i * 2 * B, blocks);
            let p: Vec<bool> = buf
                .chunks(PIECE)
                .map(|c| {
                    assert!(all(c, NEW) || all(c, 0), "mixed piece");
                    c[0] == NEW
                })
                .collect();
            let n = p.iter().filter(|&&x| x).count();
            if n == 0 {
                lost += 1;
            } else if n == p.len() {
                applied += 1;
            } else if is_prefix(&p) {
                torn += 1;
            } else {
                holes += 1;
            }
        }
        // Expected 100, 200, 300, 400 of 1000.
        assert!((60..=140).contains(&lost), "lost {lost}");
        assert!((150..=250).contains(&torn), "torn {torn}");
        assert!((240..=360).contains(&holes), "holes {holes}");
        assert!((340..=460).contains(&applied), "applied {applied}");
    }

    // read_at takes any range inside the file and agrees with read.
    #[test]
    fn read_at_unaligned() {
        let mut d = disk();
        d.poke(SEG, &fill(1, OLD));
        completed_write(&mut d, SEG + B, &fill(1, NEW));
        let buf = d.read_at(SEG + B - 3, 6);
        assert_eq!(buf, [OLD, OLD, OLD, NEW, NEW, NEW]);
        assert_eq!(d.read_at(DISK - 1, 1), [0]);
        assert!(d.read_at(DISK, 0).is_empty());
        assert_eq!(
            d.read_at(SEG, 2 * BU),
            d.read(SEG, u32::try_from(2 * BU).unwrap())
        );
        assert_eq!(d.read(SEG + 1, 2), [OLD, OLD]);
        assert_eq!(d.size(), DISK);
    }

    #[test]
    #[should_panic(expected = "outside the file")]
    fn read_past_end_panics() {
        disk().read(DISK - B, 2 * BLOCK);
    }

    #[test]
    #[should_panic(expected = "outside the file")]
    fn read_at_past_end_panics() {
        disk().read_at(DISK - 1, 2);
    }

    #[test]
    #[should_panic(expected = "outside the file")]
    fn poke_past_end_panics() {
        disk().poke(DISK - 1, &[1, 2]);
    }

    #[test]
    #[should_panic(expected = "IO:")]
    fn trim_misaligned_panics() {
        disk().trim(SEG + 512, B);
    }

    #[test]
    #[should_panic(expected = "IO:")]
    fn trim_past_end_panics() {
        disk().trim(DISK - B, 2 * B);
    }

    #[test]
    #[should_panic(expected = "multiple of BLOCK")]
    fn new_with_misaligned_size_panics() {
        SimDisk::new(SEG_BASE + 512);
    }

    #[test]
    #[should_panic(expected = "over 100")]
    fn crash_profile_over_100_panics() {
        let p = CrashProfile {
            lose_pct: 50,
            torn_pct: 30,
            holes_pct: 21,
        };
        disk().crash(&mut Rng::new(0), &p);
    }

    #[test]
    fn crash_profile_of_exactly_100_is_accepted() {
        let p = CrashProfile {
            lose_pct: 50,
            torn_pct: 30,
            holes_pct: 20,
        };
        disk().crash(&mut Rng::new(0), &p);
    }

    #[test]
    #[should_panic(expected = "WriteToken already used")]
    fn complete_write_twice_panics() {
        let mut d = disk();
        let t = d.submit_write(SEG, &fill(1, NEW)).unwrap();
        d.complete_write(t);
        d.complete_write(t);
    }

    #[test]
    #[should_panic(expected = "WriteToken already used")]
    fn complete_write_after_sync_panics() {
        let mut d = disk();
        let t = d.submit_write(SEG, &fill(1, NEW)).unwrap();
        d.complete_write(t);
        let s = d.submit_sync();
        d.complete_sync(s);
        d.complete_write(t);
    }

    #[test]
    #[should_panic(expected = "WriteToken from before the last crash")]
    fn complete_write_after_crash_panics() {
        let mut d = disk();
        let t = d.submit_write(SEG, &fill(1, NEW)).unwrap();
        d.crash(&mut Rng::new(0), &APPLY_ALL);
        d.complete_write(t);
    }

    #[test]
    #[should_panic(expected = "unknown WriteToken")]
    fn complete_write_unknown_panics() {
        let mut d = disk();
        let t = d.submit_write(SEG, &fill(1, NEW)).unwrap();
        d.complete_write(WriteToken { id: t.id + 1, ..t });
    }

    // A token of another disk panics even when its write id is pending on this disk.
    #[test]
    #[should_panic(expected = "WriteToken from another SimDisk")]
    fn complete_write_with_token_of_other_disk_panics() {
        let mut other = disk();
        let foreign = other.submit_write(SEG, &fill(1, OLD)).unwrap();
        let mut d = disk();
        let own = d.submit_write(SEG, &fill(1, NEW)).unwrap();
        assert_eq!(foreign.id, own.id);
        d.complete_write(foreign);
    }

    // The foreign write token was refused before it changed anything.
    #[test]
    fn token_of_other_disk_changes_nothing() {
        let mut other = disk();
        let foreign_w = other.submit_write(SEG, &fill(1, OLD)).unwrap();
        other.complete_write(foreign_w);
        let foreign_s = other.submit_sync();
        let mut d = disk();
        let _own = d.submit_write(SEG, &fill(1, NEW)).unwrap();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            d.complete_write(foreign_w);
        }));
        assert!(caught.is_err());
        assert!(all(&read_blocks(&d, SEG, 1), 0));
        let own_t2 = d.submit_write(SEG + B, &fill(1, NEW)).unwrap();
        d.complete_write(own_t2);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            d.complete_sync(foreign_s);
        }));
        assert!(caught.is_err());
        assert!(!d.is_stable(SEG + B, BU));
    }

    #[test]
    #[should_panic(expected = "SyncToken already used")]
    fn complete_sync_twice_panics() {
        let mut d = disk();
        let s = d.submit_sync();
        d.complete_sync(s);
        d.complete_sync(s);
    }

    #[test]
    #[should_panic(expected = "SyncToken from before the last crash")]
    fn complete_sync_after_crash_panics() {
        let mut d = disk();
        let s = d.submit_sync();
        d.crash(&mut Rng::new(0), &APPLY_ALL);
        d.complete_sync(s);
    }

    #[test]
    #[should_panic(expected = "unknown SyncToken")]
    fn complete_sync_unknown_panics() {
        let mut d = disk();
        let s = d.submit_sync();
        d.complete_sync(SyncToken { id: s.id + 1, ..s });
    }

    // A sync token of another disk panics even when its sync id is pending on this disk.
    #[test]
    #[should_panic(expected = "SyncToken from another SimDisk")]
    fn complete_sync_with_token_of_other_disk_panics() {
        let mut other = disk();
        let foreign = other.submit_sync();
        let mut d = disk();
        completed_write(&mut d, SEG, &fill(1, NEW));
        let own = d.submit_sync();
        assert_eq!(foreign.id, own.id);
        d.complete_sync(foreign);
    }

    // Trimming completed writes whole leaves nothing tracked behind.
    #[test]
    fn trim_forgets_completed_writes_trimmed_whole() {
        let mut d = disk();
        for _ in 0..10_000 {
            completed_write(&mut d, SEG, &fill(1, NEW));
            d.trim(SEG, B);
        }
        assert_eq!(d.pending.len(), 0);
        assert!(d.completed.is_empty());
        assert!(d.touching.is_empty());

        // Trimmed before completion: kept until complete_write, then forgotten; the
        // token is then used up.
        let t = d.submit_write(SEG, &fill(2, NEW)).unwrap();
        d.trim(SEG, 2 * B);
        assert_eq!(d.pending.len(), 1);
        d.complete_write(t);
        assert_eq!(d.pending.len(), 0);
        assert!(d.completed.is_empty());
        let again = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            d.complete_write(t);
        }));
        assert!(again.is_err());

        // A write trimmed in part is kept, with only its other block.
        completed_write(&mut d, SEG, &fill(2, NEW));
        d.trim(SEG, B);
        assert_eq!(d.pending.len(), 1);
        assert!(all(&read_blocks(&d, SEG + B, 1), NEW));
        assert!(d.is_stable(0, usize::try_from(SEG).unwrap() + BU));
        assert!(all(&read_blocks(&d, 0, 1), 0));
    }

    // Tokens issued after a crash work as usual.
    #[test]
    fn tokens_after_crash_work() {
        let mut d = disk();
        let _ = d.submit_write(SEG, &fill(1, NEW)).unwrap();
        let _ = d.submit_sync();
        d.crash(&mut Rng::new(0), &LOSE_ALL);
        // The crash forgot the pending write, the pending sync and the mark.
        let state = format!("{d:?}");
        for empty in ["pending_writes: 0", "pending_syncs: 0", "marks: 0"] {
            assert!(state.contains(empty), "{state}");
        }
        durable_write(&mut d, SEG, &fill(1, OLD));
        assert!(d.is_stable(SEG, BU));
        d.crash(&mut Rng::new(0), &LOSE_ALL);
        assert!(all(&read_blocks(&d, SEG, 1), OLD));
    }

    // One sync covering two overlapping writes completed in reverse order: they reach
    // `stable` in submission order, so the later-submitted write stays visible.
    #[test]
    fn sync_covering_overlapping_writes_applies_them_in_submission_order() {
        let mut d = disk();
        let a = d.submit_write(0, &fill(1, 0x11)).unwrap();
        let b = d.submit_write(0, &fill(1, 0x22)).unwrap();
        d.complete_write(b);
        d.complete_write(a);
        assert!(all(&read_blocks(&d, 0, 1), 0x22));
        let s = d.submit_sync();
        d.complete_sync(s);
        assert!(all(&read_blocks(&d, 0, 1), 0x22));
        assert!(d.is_stable(0, BU));
        d.crash(&mut Rng::new(7), &LOSE_ALL);
        assert!(all(&read_blocks(&d, 0, 1), 0x22));
    }

    // A write trimmed whole draws no fate at a crash, whether it completed before the
    // trim or is still only submitted, and wherever it sits in the queue: the other
    // write's holes pattern and the generator's state after the crash are the same as
    // when the trimmed write never existed.
    #[test]
    fn write_trimmed_whole_draws_no_fate() {
        /// Where A (trimmed whole) is submitted relative to B, and whether A completed
        /// before the trim. Returns B's pattern and the next number of the crash `Rng`.
        fn run(a: Option<(bool, bool)>) -> (Vec<bool>, u64) {
            let mut d = disk();
            let submit_a = |d: &mut SimDisk, complete_first: bool| {
                let t = d.submit_write(SEG, &fill(1, 0x11)).unwrap();
                if complete_first {
                    d.complete_write(t);
                }
                d.trim(SEG, B);
            };
            if let Some((true, complete_first)) = a {
                submit_a(&mut d, complete_first);
            }
            completed_write(&mut d, SEG + B, &fill(1, NEW));
            if let Some((false, complete_first)) = a {
                submit_a(&mut d, complete_first);
            }
            let mut rng = Rng::new(7);
            d.crash(&mut rng, &HOLES_ALL);
            let pattern = read_blocks(&d, SEG + B, 1)
                .chunks(PIECE)
                .map(|c| c[0] == NEW)
                .collect();
            (pattern, rng.next_u64())
        }
        let alone = run(None);
        for a_first in [true, false] {
            for complete_first in [true, false] {
                assert_eq!(
                    run(Some((a_first, complete_first))),
                    alone,
                    "A first: {a_first}, A completed before trim: {complete_first}"
                );
            }
        }
        // A write trimmed only in part still draws, so the pattern moves.
        let mut d = disk();
        let _t = d.submit_write(SEG + 2 * B, &fill(2, 0x11)).unwrap();
        d.trim(SEG + 2 * B, B);
        completed_write(&mut d, SEG + B, &fill(1, NEW));
        d.crash(&mut Rng::new(7), &HOLES_ALL);
        let moved: Vec<bool> = read_blocks(&d, SEG + B, 1)
            .chunks(PIECE)
            .map(|c| c[0] == NEW)
            .collect();
        assert_ne!(moved, alone.0);
    }

    // A write trimmed whole before it completes gives up its data at once; its token
    // stays valid until complete_write, which forgets it.
    #[test]
    fn write_trimmed_whole_before_completion_keeps_no_data() {
        let mut d = SimDisk::new(SEG_BASE + 4096 * B);
        let t = d.submit_write(SEG, &fill(4096, NEW)).unwrap();
        d.trim(SEG, 4096 * B);
        let w = &d.pending[&t.id];
        assert_eq!(w.blocks.capacity(), 0);
        assert!(w.is_empty());
        assert!(d.touching.is_empty());
        assert!(d.marks.is_empty());
        d.crash(&mut Rng::new(0), &APPLY_ALL);
        assert!(all(&read_blocks(&d, SEG, 4), 0));

        let t = d.submit_write(SEG, &fill(2, NEW)).unwrap();
        d.trim(SEG, 2 * B);
        assert_eq!(d.pending[&t.id].blocks.capacity(), 0);
        d.complete_write(t);
        assert!(d.pending.is_empty());
        assert!(d.completed.is_empty());
        assert!(all(&read_blocks(&d, SEG, 2), 0));
    }

    // One sync covering many writes to the same block: the last submitted is durable.
    #[test]
    fn sync_covering_many_overlapping_writes_keeps_last_submitted() {
        let mut d = disk();
        let tokens: Vec<WriteToken> = (1..=200u8)
            .map(|v| d.submit_write(0, &fill(1, v)).unwrap())
            .collect();
        // Complete in an order unrelated to submission.
        for &i in &[3usize, 199, 0, 100] {
            d.complete_write(tokens[i]);
        }
        for (i, &t) in tokens.iter().enumerate() {
            if ![3, 199, 0, 100].contains(&i) {
                d.complete_write(t);
            }
        }
        let s = d.submit_sync();
        d.complete_sync(s);
        assert!(all(&read_blocks(&d, 0, 1), 200));
        assert!(d.is_stable(0, BU));
        assert!(d.touching.is_empty());
        assert!(d.pending.is_empty());
    }

    /// Blocks of the reference-model test: four below `SEG_BASE` (free rewrites) and four
    /// from `SEG_BASE` (INV-10 applies).
    const MODEL_SLOTS: usize = 8;
    const GROUP: usize = 4;

    fn slot_offset(slot: usize) -> u64 {
        let base = if slot < GROUP { 0 } else { SEG };
        base + (slot % GROUP) as u64 * B
    }

    /// A pending write of the reference model: one fill byte per block, `None` once trimmed.
    struct MWrite {
        first: usize,
        bytes: Vec<Option<u8>>,
        done: Option<u64>,
        token: WriteToken,
    }

    impl MWrite {
        fn byte(&self, slot: usize) -> Option<u8> {
            let i = slot.checked_sub(self.first)?;
            self.bytes.get(i).copied().flatten()
        }
    }

    /// The contract written as literally as possible, over whole blocks of one fill byte.
    #[derive(Default)]
    struct Model {
        stable: [u8; MODEL_SLOTS],
        writes: Vec<MWrite>,
        syncs: Vec<(SyncToken, u64)>,
        marks: [bool; MODEL_SLOTS],
        next_done: u64,
    }

    impl Model {
        /// `stable` overlaid with the completed pending writes in submission order.
        fn read(&self, slot: usize) -> u8 {
            let mut v = self.stable[slot];
            for w in &self.writes {
                if let (Some(_), Some(b)) = (w.done, w.byte(slot)) {
                    v = b;
                }
            }
            v
        }

        fn is_stable(&self, slot: usize) -> bool {
            self.writes.iter().all(|w| w.byte(slot).is_none())
        }
    }

    /// Compares reads and is_stable of every block. Blocks hold one fill byte (the test
    /// uses no torn crash), so the first and last byte stand for the block unless
    /// `whole` asks for every byte.
    fn assert_same(d: &SimDisk, m: &Model, ctx: &str, whole: bool) {
        for slot in 0..MODEL_SLOTS {
            let want = m.read(slot);
            let at = slot_offset(slot);
            let same = if whole {
                all(&read_blocks(d, at, 1), want)
            } else {
                d.read(at, 1) == [want] && d.read(at + B - 1, 1) == [want]
            };
            assert!(same, "{ctx}: slot {slot} should read {want:#x}");
            assert_eq!(
                d.is_stable(slot_offset(slot), BU),
                m.is_stable(slot),
                "{ctx}: is_stable of slot {slot}"
            );
        }
    }

    // Random operation sequences give the same reads and the same is_stable as the
    // literal reference model. At each completed sync, a block's reads change exactly
    // when an older completed write not covered by the sync resurfaces over a covered
    // write submitted after it; the spec's overlay rule makes this possible, so a sync
    // does not leave reads unchanged in general.
    #[test]
    fn matches_literal_reference_model() {
        let (mut syncs_done, mut syncs_changing) = (0, 0);
        for seed in 0..300u64 {
            let mut ops = Rng::new(seed);
            let mut d = disk();
            let mut m = Model::default();
            let mut fill_byte: u8 = 0;
            for step in 0..60 {
                let ctx = format!("seed {seed} step {step}");
                let r = ops.below(100);
                if r < 35 {
                    // Submit a 1- or 2-block write inside one group.
                    let group = ops.below(2) as usize * GROUP;
                    let start = group + ops.below(GROUP as u64) as usize;
                    let blocks = (1 + ops.below(2) as usize).min(group + GROUP - start);
                    fill_byte = fill_byte.wrapping_add(1).max(1);
                    let res = d.submit_write(slot_offset(start), &fill(blocks, fill_byte));
                    let marked = (start..start + blocks).any(|s| m.marks[s]);
                    match res {
                        Err(e) => assert!(marked && e.starts_with("INV-10:"), "{ctx}: {e}"),
                        Ok(token) => {
                            assert!(!marked, "{ctx}: INV-10 not enforced");
                            if start >= GROUP {
                                m.marks[start..start + blocks].fill(true);
                            }
                            m.writes.push(MWrite {
                                first: start,
                                bytes: vec![Some(fill_byte); blocks],
                                done: None,
                                token,
                            });
                        }
                    }
                } else if r < 60 {
                    let open: Vec<usize> = (0..m.writes.len())
                        .filter(|&i| m.writes[i].done.is_none())
                        .collect();
                    if !open.is_empty() {
                        let i = open[ops.below(open.len() as u64) as usize];
                        d.complete_write(m.writes[i].token);
                        m.writes[i].done = Some(m.next_done);
                        m.next_done += 1;
                    }
                } else if r < 70 {
                    let s = d.submit_sync();
                    m.syncs.push((s, m.next_done));
                } else if r < 82 {
                    if !m.syncs.is_empty() {
                        let (s, snapshot) =
                            m.syncs.remove(ops.below(m.syncs.len() as u64) as usize);
                        let covered = |w: &MWrite| w.done.is_some_and(|x| x < snapshot);
                        // Predict, per block, whether an older uncovered completed write
                        // resurfaces over the last covered write.
                        let resurfaces: Vec<bool> = (0..MODEL_SLOTS)
                            .map(|slot| {
                                let last_covered = m
                                    .writes
                                    .iter()
                                    .rposition(|w| covered(w) && w.byte(slot).is_some());
                                let last_other = m.writes.iter().rposition(|w| {
                                    !covered(w) && w.done.is_some() && w.byte(slot).is_some()
                                });
                                matches!((last_covered, last_other), (Some(c), Some(o)) if o < c)
                            })
                            .collect();
                        let before: Vec<u8> = (0..MODEL_SLOTS).map(|s| m.read(s)).collect();
                        d.complete_sync(s);
                        let mut kept = Vec::new();
                        for w in m.writes.drain(..) {
                            if covered(&w) {
                                for (i, b) in w.bytes.iter().enumerate() {
                                    if let Some(b) = b {
                                        m.stable[w.first + i] = *b;
                                    }
                                }
                            } else {
                                kept.push(w);
                            }
                        }
                        m.writes = kept;
                        syncs_done += 1;
                        let mut changed_any = false;
                        for slot in 0..MODEL_SLOTS {
                            let changed = m.read(slot) != before[slot];
                            assert_eq!(changed, resurfaces[slot], "{ctx}: slot {slot}");
                            changed_any |= changed;
                        }
                        syncs_changing += usize::from(changed_any);
                    }
                } else if r < 92 {
                    let group = ops.below(2) as usize * GROUP;
                    let start = group + ops.below(GROUP as u64) as usize;
                    let blocks = (1 + ops.below(2) as usize).min(group + GROUP - start);
                    d.trim(slot_offset(start), blocks as u64 * B);
                    for s in start..start + blocks {
                        m.stable[s] = 0;
                        m.marks[s] = false;
                        for w in &mut m.writes {
                            if let Some(i) = s.checked_sub(w.first) {
                                if let Some(b) = w.bytes.get_mut(i) {
                                    *b = None;
                                }
                            }
                        }
                    }
                } else if r < 96 {
                    let apply = ops.below(2) == 0;
                    let profile = if apply { APPLY_ALL } else { LOSE_ALL };
                    d.crash(&mut Rng::new(seed), &profile);
                    if apply {
                        for w in &m.writes {
                            for (i, b) in w.bytes.iter().enumerate() {
                                if let Some(b) = b {
                                    m.stable[w.first + i] = *b;
                                }
                            }
                        }
                    }
                    m.writes.clear();
                    m.syncs.clear();
                    m.marks = [false; MODEL_SLOTS];
                }
                assert_same(&d, &m, &ctx, false);
            }
            assert_same(&d, &m, &format!("seed {seed} end"), true);
        }
        // Most completed syncs leave reads as they were, but some do change them.
        assert!(syncs_changing > 0, "{syncs_changing} of {syncs_done}");
        assert!(
            syncs_changing * 4 < syncs_done,
            "{syncs_changing} of {syncs_done}"
        );
    }
}
