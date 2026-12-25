//! T-3.1: a store created by `format`, read back from the simulated disk.

use emberkv_core::api::{Action, IoBuf};
use emberkv_core::consts::{SB_SIZE, SEG_BASE, SEG_SIZE};
use emberkv_core::superblock::{
    decode_superblock, format, pick_superblock, superblock_offset, FormatConfig, Superblock,
};
use emberkv_core::types::{SegId, Time};
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::rng::Rng;

const SSD_SEGS: u32 = 4;
const STORE_ID: [u8; 16] = *b"0123456789abcdef";
const NOW: Time = Time {
    mono_ns: 5,
    wall_s: 1_700_000_000,
};

fn cfg() -> FormatConfig {
    FormatConfig {
        shard_id: 2,
        nshards: 3,
        ssd_segs: SSD_SEGS,
        nbuckets: 640,
    }
}

fn want(sb_seq: u64) -> Superblock {
    Superblock {
        shard_id: 2,
        nshards: 3,
        store_id: STORE_ID,
        hash_seed: 0xFEED,
        ssd_segs: SSD_SEGS,
        nbuckets: 640,
        sb_seq,
        clean: false,
        ckpt_first_seg: None,
        d0_first_seg: SegId(0),
        ckpt_lsn: 0,
        wall_floor: NOW.wall_s,
        epoch: 0,
    }
}

fn read_sb(disk: &SimDisk, sb_seq: u64) -> Vec<u8> {
    disk.read(superblock_offset(sb_seq), SB_SIZE as u32)
}

/// Carries out the actions of `format` one by one, each to its completion.
fn run_format(disk: &mut SimDisk) {
    let mut out = Vec::new();
    format(&cfg(), STORE_ID, 0xFEED, NOW, &mut out);
    for action in out {
        match action {
            Action::Write { offset, buf, .. } => {
                let IoBuf::Owned(buf) = buf else {
                    panic!("format shares no buffer");
                };
                assert!(offset + buf.len() as u64 <= SEG_BASE, "write at {offset}");
                let token = disk
                    .submit_write(offset, buf.as_slice())
                    .expect("valid write");
                disk.complete_write(token);
            }
            Action::Sync { .. } => {
                let token = disk.submit_sync();
                disk.complete_sync(token);
            }
            other => panic!("unexpected action {other:?}"),
        }
    }
}

// Acceptance 5.
#[test]
fn a_formatted_disk_holds_two_superblocks_and_nothing_else() {
    let mut disk = SimDisk::new(SEG_BASE + u64::from(SSD_SEGS) * u64::from(SEG_SIZE));
    run_format(&mut disk);
    // The final sync covers both writes: losing everything unsynced changes nothing.
    let lose_all = CrashProfile {
        lose_pct: 100,
        torn_pct: 0,
        holes_pct: 0,
    };
    disk.crash(&mut Rng::new(1), &lose_all);

    assert_eq!(decode_superblock(&disk.read(0, 4096)), Ok(want(1)));
    assert_eq!(decode_superblock(&disk.read(4096, 4096)), Ok(want(2)));
    let picked = pick_superblock(&read_sb(&disk, 1), &read_sb(&disk, 2));
    assert_eq!(picked, Some(want(2)));

    let mut at = 2 * SB_SIZE;
    while at < disk.size() {
        assert!(disk.read(at, 4096).iter().all(|&b| b == 0), "offset {at}");
        at += 4096;
    }
}
