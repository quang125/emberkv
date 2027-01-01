//! Table of the I/O actions in flight (`docs/architecture.md` section 9.5):
//! what each `IoId` was submitted for.

use crate::api::IoId;
use crate::ops::OpId;
use crate::types::{Addr, SegId};

/// What a read of the opening of a store brings (`recover`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootItem {
    /// A superblock copy: 0 at offset 0, 1 after it.
    Superblock(usize),
    /// A whole D0 segment.
    D0(SegId),
    /// A whole CKPT segment.
    Ckpt(SegId),
}

/// What an I/O action is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoPurpose {
    /// A `Write` of the D0 commit in flight.
    CommitWrite,
    /// The `Sync` of the D0 commit in flight.
    CommitSync,
    /// A `Read` while the store opens; `reread` when it is the second one of
    /// the same item.
    BootRead { item: BootItem, reread: bool },
    /// The `Write` of a superblock.
    SbWrite,
    /// The `Sync` of a superblock.
    SbSync,
    /// A `Read` of the cold candidate of a GET. The candidate, and whether it
    /// is being read again, are in the `Pending::GetCold` of `op`.
    GetRead { op: OpId },
    /// A `Read` that verifies the cold candidate at `addr` for `op`, a durable
    /// write or a replayed record. `span` is the one of its slot; `reread` when
    /// it is the second read of the candidate.
    VerifyRead {
        op: OpId,
        addr: Addr,
        span: u8,
        reread: bool,
    },
    /// The `Write` of the closed cache segment `seg`, in its use `seg_seq`.
    CacheWrite { seg: SegId, seg_seq: u64 },
    /// The `Read` of the whole cache segment `seg`, in its use `seg_seq`, to
    /// reclaim it; `reread` when it is the second one.
    CacheRead {
        seg: SegId,
        seg_seq: u64,
        reread: bool,
    },
    /// The `Read` of the whole durable segment `seg`, in its use `seg_seq`, for
    /// the cleaner to sweep it.
    CleanRead { seg: SegId, seg_seq: u64 },
    /// A `Write` of the D1 or D2 segment `seg`, in its use `seg_seq`.
    CopyWrite { seg: SegId, seg_seq: u64 },
    /// The `Sync` of D1 and D2 in step 1 of a checkpoint.
    CopySync,
    /// The one `Write` of the CKPT segment `seg`, in its use `seg_seq`.
    CkptWrite { seg: SegId, seg_seq: u64 },
    /// The `Sync` after the last `CkptWrite` of a checkpoint. It is never the
    /// `Sync` of a commit, whatever it happens to cover, nor the other way round.
    CkptSync,
}

/// Bits of an `IoId` that hold the entry index; the bits above hold the
/// generation of the entry.
const INDEX_BITS: u32 = u32::BITS;

/// One entry of the slab. `generation` grows each time the entry is released, so an
/// `IoId` that was taken does not match the next use of its entry.
#[derive(Debug)]
struct Entry {
    generation: u32,
    purpose: Option<IoPurpose>,
}

/// Slab of the I/O actions waiting for their completion event.
#[derive(Debug, Default)]
pub struct IoTable {
    entries: Vec<Entry>,
    /// Indexes of `entries` that hold nothing.
    free: Vec<u32>,
}

impl IoTable {
    pub fn new() -> IoTable {
        IoTable::default()
    }

    /// Record an action for `purpose`. The id differs from every id still waiting.
    pub fn alloc(&mut self, purpose: IoPurpose) -> IoId {
        let index = self.free.pop().unwrap_or_else(|| {
            // Entries are as many as the actions in flight at once, far below 2^32.
            let index = self.entries.len() as u32;
            self.entries.push(Entry {
                generation: 0,
                purpose: None,
            });
            index
        });
        let entry = &mut self.entries[index as usize];
        entry.purpose = Some(purpose);
        IoId((u64::from(entry.generation) << INDEX_BITS) | u64::from(index))
    }

    /// What is waiting for its completion, in table order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &IoPurpose> {
        self.entries.iter().filter_map(|e| e.purpose.as_ref())
    }

    /// Remove the entry of `io` and return its purpose; `None` for an id that
    /// is not waiting.
    pub fn take(&mut self, io: IoId) -> Option<IoPurpose> {
        // Low half: index; high half: generation.
        let index = io.0 as u32;
        let generation = (io.0 >> INDEX_BITS) as u32;
        let entry = self.entries.get_mut(usize::try_from(index).ok()?)?;
        if entry.generation != generation {
            return None;
        }
        let purpose = entry.purpose.take()?;
        entry.generation = entry.generation.wrapping_add(1);
        self.free.push(index);
        Some(purpose)
    }

    /// What `io` was submitted for; `None` for an id that is not waiting.
    #[cfg(test)]
    pub(crate) fn purpose(&self, io: IoId) -> Option<IoPurpose> {
        let entry = self.entries.get(io.0 as u32 as usize)?;
        entry
            .purpose
            .filter(|_| u64::from(entry.generation) == io.0 >> INDEX_BITS)
    }

    /// Purposes of the actions still waiting, in table order.
    pub fn purposes(&self) -> impl Iterator<Item = IoPurpose> + '_ {
        self.entries.iter().filter_map(|e| e.purpose)
    }

    /// Actions still waiting.
    pub fn len(&self) -> usize {
        self.entries.len() - self.free.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Acceptance 8.
    #[test]
    fn take_returns_each_purpose_once() {
        let mut t = IoTable::new();
        assert!(t.is_empty());
        let a = t.alloc(IoPurpose::CommitWrite);
        let b = t.alloc(IoPurpose::CommitSync);
        let c = t.alloc(IoPurpose::CommitWrite);
        assert_eq!((t.len(), t.is_empty()), (3, false));
        let syncs = t.purposes().filter(|&p| p == IoPurpose::CommitSync);
        assert_eq!((t.purposes().count(), syncs.count()), (3, 1));
        assert_eq!(t.take(b), Some(IoPurpose::CommitSync));
        assert_eq!(t.take(b), None);
        assert_eq!(t.len(), 2);
        assert_eq!(t.take(a), Some(IoPurpose::CommitWrite));
        assert_eq!(t.take(c), Some(IoPurpose::CommitWrite));
        assert_eq!(t.take(c), None);
        assert_eq!((t.len(), t.is_empty()), (0, true));
    }

    #[test]
    fn ids_in_flight_are_distinct_and_old_ids_stay_dead() {
        let mut t = IoTable::new();
        let mut waiting = Vec::new();
        let mut taken: Vec<IoId> = Vec::new();
        for round in 0..200usize {
            let id = t.alloc(IoPurpose::CommitWrite);
            assert!(!waiting.contains(&id), "round {round}: {id:?} is waiting");
            assert!(!taken.contains(&id), "round {round}: {id:?} came back");
            waiting.push(id);
            if round % 3 != 0 {
                let id = waiting.remove(round % waiting.len());
                assert_eq!(t.take(id), Some(IoPurpose::CommitWrite));
                taken.push(id);
            }
            for &old in &taken {
                assert_eq!(t.take(old), None);
            }
            assert_eq!(t.len(), waiting.len());
        }
        // Entries are reused: the slab is as big as the most ids in flight.
        assert!(t.entries.len() <= waiting.len() + 1);
    }

    // T-4.1: the read of a GET names the operation it is for.
    #[test]
    fn a_get_read_gives_back_its_operation() {
        let mut t = IoTable::new();
        let mut ops = crate::ops::OpTable::new();
        let queued = || {
            crate::ops::Pending::Queued(crate::ops::Request {
                conn: None,
                req_id: 0,
                op: crate::api::Op::Stats,
                arrived: crate::types::Time {
                    mono_ns: 0,
                    wall_s: 0,
                },
            })
        };
        let (a, b) = (ops.insert(queued()), ops.insert(queued()));
        let (io_a, io_b) = (
            t.alloc(IoPurpose::GetRead { op: a }),
            t.alloc(IoPurpose::GetRead { op: b }),
        );
        assert_eq!(t.take(io_b), Some(IoPurpose::GetRead { op: b }));
        assert_eq!(t.take(io_a), Some(IoPurpose::GetRead { op: a }));
        assert_ne!(IoPurpose::GetRead { op: a }, IoPurpose::GetRead { op: b });
    }

    #[test]
    fn unknown_ids_are_none() {
        let mut t = IoTable::new();
        assert_eq!(t.take(IoId(0)), None);
        let id = t.alloc(IoPurpose::CommitSync);
        for other in [id.0 + 1, id.0 + (1 << 32), u64::MAX] {
            assert_eq!(t.take(IoId(other)), None);
        }
        assert_eq!(t.take(id), Some(IoPurpose::CommitSync));
    }
}
