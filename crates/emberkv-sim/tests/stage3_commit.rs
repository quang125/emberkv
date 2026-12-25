//! T-3.2: the D0 log against the simulated disk, which refuses a second write
//! to a block (INV-10) and loses at a crash what no sync covered.

use std::collections::VecDeque;

use emberkv_core::api::{Action, IoBuf, IoId};
use emberkv_core::commit::{D0Log, D0Record};
use emberkv_core::consts::{SEG_BASE, SEG_HDR, SEG_SIZE, VAL_MAX};
use emberkv_core::io::{IoPurpose, IoTable};
use emberkv_core::record::{decode_seg_header, walk_segment, WalkStop};
use emberkv_core::segtab::{ssd_offset, SegTab};
use emberkv_core::types::{Lsn, SegId, Stream, Time};
use emberkv_sim::disk::{CrashProfile, SimDisk, WriteToken};
use emberkv_sim::rng::Rng;

const SSD_SEGS: u32 = 16;
const EPOCH: u32 = 3;
const NOW: Time = Time {
    mono_ns: 0,
    wall_s: 100,
};

/// Segments the test log runs through before it stops.
const SEGS_FILLED: u32 = 4;

struct Rig {
    disk: SimDisk,
    segs: SegTab,
    io: IoTable,
    log: D0Log,
    writes: VecDeque<(IoId, WriteToken)>,
    batches: u32,
}

impl Rig {
    fn new() -> Rig {
        let mut segs = SegTab::new(SEGS_FILLED + 2, SSD_SEGS, 77);
        segs.set_epoch(EPOCH);
        let first = segs.reserve_ssd(Stream::D0).expect("room");
        Rig {
            disk: SimDisk::new(SEG_BASE + u64::from(SSD_SEGS) * u64::from(SEG_SIZE)),
            segs,
            io: IoTable::new(),
            log: D0Log::new(first, EPOCH),
            writes: VecDeque::new(),
            batches: 0,
        }
    }

    /// Starts a commit if one can start, and submits its writes.
    fn pump(&mut self) {
        let mut out = Vec::new();
        if self.log.pump(&mut self.segs, &mut self.io, &mut out) {
            self.batches += 1;
        }
        for action in out {
            let Action::Write { io, offset, buf } = action else {
                panic!("pump emitted {action:?}");
            };
            let IoBuf::Owned(buf) = buf else {
                panic!("commit writes own their buffer");
            };
            let token = self
                .disk
                .submit_write(offset, buf.as_slice())
                .expect("no block is submitted twice (INV-10)");
            self.writes.push_back((io, token));
        }
    }

    /// Completes one write; when it was the last one, also the sync it triggers.
    fn complete_one(&mut self) {
        let Some((io, token)) = self.writes.pop_back() else {
            return;
        };
        self.disk.complete_write(token);
        assert_eq!(self.io.take(io), Some(IoPurpose::CommitWrite));
        let mut out = Vec::new();
        self.log.on_write_done(io, &mut out);
        assert_eq!(out.is_empty(), !self.writes.is_empty());
        for action in out {
            let Action::Sync { io } = action else {
                panic!("on_write_done emitted {action:?}");
            };
            let token = self.disk.submit_sync();
            self.disk.complete_sync(token);
            assert_eq!(self.io.take(io), Some(IoPurpose::CommitSync));
            self.log.on_sync_done(io, &mut self.segs);
        }
    }

    /// LSNs and values on disk, following the D0 chain from segment 0.
    fn records_on_disk(&self) -> Vec<(Lsn, Vec<u8>)> {
        let mut records = Vec::new();
        let mut next = Some(SegId(0));
        let mut chain_seq = 1;
        while let Some(seg) = next {
            let image = self.disk.read(ssd_offset(seg, 0), SEG_SIZE);
            // The reserved segment at the end of the chain was never written.
            let Ok(header) = decode_seg_header(&image) else {
                break;
            };
            assert_eq!((header.seg_id, header.chain_seq), (seg, chain_seq));
            assert_eq!((header.stream, header.epoch), (Stream::D0, EPOCH));
            let stop = walk_segment(&image, SEG_HDR, self.segs.record_crc(), |_, rec| {
                assert_eq!(rec.epoch, EPOCH);
                records.push((rec.lsn, rec.value.to_vec()));
                true
            });
            assert_eq!(stop, WalkStop::End);
            next = header.next_seg;
            chain_seq += 1;
        }
        records
    }
}

// Acceptance 5, and what INV-17 rests on: the durable LSN is on the disk.
#[test]
fn many_batches_never_write_a_block_twice_and_survive_a_crash() {
    for seed in 0..4 {
        let mut rng = Rng::new(seed);
        let mut r = Rig::new();
        let mut values: Vec<Vec<u8>> = Vec::new();
        while r.log.open_seg() < Some(SegId(SEGS_FILLED)) {
            for _ in 0..rng.below(12) {
                // Mostly small records, so batches end anywhere in a block.
                let max = if rng.below(3) == 0 { VAL_MAX } else { 300 };
                let value = vec![values.len() as u8; rng.below(max as u64 + 1) as usize];
                let rec = D0Record {
                    expire_at: 0,
                    tombstone: false,
                    key: b"key",
                    value: &value,
                };
                let (lsn, _) = r.log.append(&mut r.segs, &rec, NOW).expect("room");
                values.push(value);
                assert_eq!(lsn, values.len() as u64);
            }
            r.pump();
            for _ in 0..rng.below(3) {
                r.complete_one();
            }
        }
        assert!(r.batches > 50, "{} batches", r.batches);

        // Lose every write no sync covered: what is left is the durable prefix.
        let lose_all = CrashProfile {
            lose_pct: 100,
            torn_pct: 0,
            holes_pct: 0,
        };
        let durable = r.log.durable_lsn();
        assert!(durable > 0);
        r.disk.crash(&mut rng, &lose_all);
        let found = r.records_on_disk();
        assert_eq!(found.len() as u64, durable, "seed {seed}");
        for (i, (lsn, value)) in found.iter().enumerate() {
            assert_eq!(*lsn, i as u64 + 1);
            assert!(*value == values[i], "seed {seed}, lsn {lsn}");
        }
    }
}
