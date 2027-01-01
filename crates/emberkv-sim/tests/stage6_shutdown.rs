//! T-6.4 shutdown and recovery on the same simulated disk.

use emberkv_core::api::{
    Action, DiskView, Event, IoBuf, Machine, Op, Phase, Response, ShardConfig,
};
use emberkv_core::consts::{
    BLOCK, CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S, RAM_SEGS_MIN_SSD, SB_SIZE, SEG_BASE, SEG_HDR,
    SEG_SIZE, VAL_MAX,
};
use emberkv_core::record::decode_seg_header;
use emberkv_core::segtab::{ssd_offset, SegState};
use emberkv_core::shard::Shard;
use emberkv_core::superblock::{
    format, pick_superblock, superblock_offset, FormatConfig, Superblock,
};
use emberkv_core::types::{Class, SegId, Stream, Time};
use emberkv_hash::Crc32c;
use emberkv_sim::clock::Clock;
use emberkv_sim::disk::{CrashProfile, SimDisk};
use emberkv_sim::harness::Harness;
use emberkv_sim::rng::Rng;

const SSD_SEGS: u32 = 64;
const WALL: u32 = 1_000;
const LOSE_ALL: CrashProfile = CrashProfile {
    lose_pct: 100,
    torn_pct: 0,
    holes_pct: 0,
};

struct Store {
    shard: Shard,
    flip_once: Option<(u64, usize)>,
}

impl Machine for Store {
    fn handle(&mut self, now: Time, mut ev: Event, out: &mut Vec<Action>) {
        // Harness has a request entry point. Reserve connection 0 for shutdown.
        if matches!(ev, Event::Request { conn: 0, .. }) {
            ev = Event::Shutdown;
        }
        if let (
            Event::ReadDone {
                result: Ok(buf), ..
            },
            Some((offset, byte)),
        ) = (&mut ev, self.flip_once)
        {
            if buf.len() == SEG_SIZE as usize
                && decode_seg_header(buf.as_slice())
                    .is_ok_and(|h| h.stream == Stream::D0 && ssd_offset(h.seg_id, 0) == offset)
            {
                buf.as_mut_slice()[byte] ^= 1;
                self.flip_once = None;
            }
        }
        self.shard.handle(now, ev, out);
    }

    fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
        self.shard.tick(now, out);
    }

    fn phase(&self) -> Phase {
        self.shard.phase()
    }

    fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String> {
        self.shard.check_invariants(disk)
    }
}

type H = Harness<Store>;

fn new_disk() -> SimDisk {
    let mut disk = SimDisk::new(SEG_BASE + u64::from(SSD_SEGS) * u64::from(SEG_SIZE));
    let mut actions = Vec::new();
    format(
        &FormatConfig {
            shard_id: 0,
            nshards: 1,
            ssd_segs: SSD_SEGS,
            nbuckets: 4096,
        },
        *b"stage6-shutdown!",
        42,
        Time {
            mono_ns: 0,
            wall_s: WALL,
        },
        &mut actions,
    );
    for a in actions {
        match a {
            Action::Write {
                offset,
                buf: IoBuf::Owned(buf),
                ..
            } => {
                let token = disk.submit_write(offset, buf.as_slice()).unwrap();
                disk.complete_write(token);
            }
            Action::Sync { .. } => {
                let token = disk.submit_sync();
                disk.complete_sync(token);
            }
            other => panic!("{other:?}"),
        }
    }
    disk
}

fn start(disk: SimDisk) -> H {
    Harness::new(
        disk,
        Clock {
            mono_ns: 0,
            wall_s: WALL,
        },
        |now, out| Store {
            shard: Shard::open(
                ShardConfig {
                    shard_id: 0,
                    nshards: 1,
                    ram_segs: RAM_SEGS_MIN_SSD,
                    ram_only: false,
                    hash_seed: 42,
                    nbuckets: 4096,
                    ckpt_d0_bytes: CKPT_D0_BYTES,
                    ckpt_max_interval_s: CKPT_MAX_INTERVAL_S,
                    ckpt_pages_per_tick: 1,
                    no_ttl_classes: false,
                },
                now,
                out,
            ),
            flip_once: None,
        },
    )
}

fn open(disk: SimDisk) -> H {
    let mut h = start(disk);
    h.run_until_idle();
    assert_eq!(
        h.machine.phase(),
        Phase::Ready,
        "{:?}",
        h.action_log().last()
    );
    h
}

fn request(h: &mut H, op: Op) -> Response {
    h.request(1, 1, op);
    h.run_until_idle();
    let replies = h.take_replies();
    assert_eq!(replies.len(), 1, "{:?}", h.action_log().last());
    replies.into_iter().next().unwrap().2
}

fn put(class: Class, key: &[u8], value: &[u8], ttl_s: u32) -> Op {
    Op::Put {
        class,
        key: key.to_vec(),
        value: value.to_vec(),
        ttl_s,
    }
}

fn get(class: Class, key: &[u8]) -> Op {
    Op::Get {
        class,
        key: key.to_vec(),
    }
}

fn put_ok(h: &mut H, class: Class, key: &[u8], value: &[u8], ttl_s: u32) {
    assert_eq!(request(h, put(class, key, value, ttl_s)), Response::Ok);
}

fn shutdown(h: &mut H) {
    h.request(0, 0, Op::Stats);
}

fn stop(mut h: H) -> SimDisk {
    shutdown(&mut h);
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Stopped);
    assert_eq!(h.action_log().last().map(String::as_str), Some("Stopped"));
    h.crash(&mut Rng::new(0), &LOSE_ALL)
}

fn chosen(disk: &SimDisk) -> Superblock {
    pick_superblock(
        &disk.read(0, SB_SIZE as u32),
        &disk.read(SB_SIZE, SB_SIZE as u32),
    )
    .unwrap()
}

fn cache_segments(h: &H) -> Vec<SegId> {
    let segs = h.machine.shard.segtab();
    segs.ssd_ids_in_use()
        .into_iter()
        .filter(|&seg| matches!(segs.meta(seg).unwrap().stream, Stream::C(_)))
        .collect()
}

// Fill RAM with generated cold records until the heated keys move into stream C.
fn spill(h: &mut H, prefix: u8, keys: [&[u8]; 2]) {
    let before = h.machine.shard.stats().ram_to_ssd;
    let value = vec![prefix; VAL_MAX];
    for (key, ttl) in keys.into_iter().zip([0, 3_600]) {
        put_ok(h, Class::Cache, key, b"on disk", ttl);
        assert_eq!(
            request(h, get(Class::Cache, key)),
            Response::Value(b"on disk".to_vec())
        );
    }
    for i in 0..5_000u32 {
        let mut key = [prefix; 5];
        key[1..].copy_from_slice(&i.to_le_bytes());
        put_ok(h, Class::Cache, &key, &value, 0);
        if h.machine.shard.stats().ram_to_ssd == before + 2 {
            return;
        }
    }
    panic!("heated keys did not spill to C");
}

fn populated() -> H {
    let mut h = open(new_disk());
    put_ok(&mut h, Class::Durable, b"durable", b"value", 0);
    spill(&mut h, b'a', [b"ssd", b"expiry"]);
    put_ok(&mut h, Class::Cache, b"ram", b"only in RAM", 0);
    h
}

#[test]
fn warm_reopen_keeps_ssd_cache_only_and_dirties_superblock() {
    let disk = stop(populated());
    let clean = chosen(&disk);
    assert!(clean.clean);
    let mut h = start(disk);
    while h.machine.phase() == Phase::Booting {
        assert_eq!(
            request_one(&mut h, get(Class::Cache, b"ssd")),
            Response::ErrNotReady
        );
        assert!(h.step());
    }
    let dirty = chosen(&h.disk);
    assert!(!dirty.clean);
    assert!(h
        .disk
        .is_stable(superblock_offset(dirty.sb_seq), SB_SIZE as usize));
    assert_eq!(dirty.epoch, clean.epoch + 1);
    assert_eq!(dirty.ckpt_first_seg, clean.ckpt_first_seg);
    assert_eq!(h.machine.shard.stats().recover_replayed, 0);
    assert_eq!(
        request(&mut h, get(Class::Cache, b"ssd")),
        Response::Value(b"on disk".to_vec())
    );
    assert_eq!(
        request(&mut h, get(Class::Cache, b"ram")),
        Response::NotFound
    );
    assert_eq!(
        request(&mut h, get(Class::Durable, b"durable")),
        Response::Value(b"value".to_vec())
    );
    h.machine.check_invariants(&h.disk).unwrap();
}

fn request_one(h: &mut H, op: Op) -> Response {
    h.request(1, 1, op);
    let mut replies = h.take_replies();
    assert_eq!(replies.len(), 1);
    replies.remove(0).2
}

#[test]
fn crash_after_warm_open_drops_all_cache() {
    let h = open(stop(populated()));
    assert!(!cache_segments(&h).is_empty());
    let mut h = open(h.crash(&mut Rng::new(0), &LOSE_ALL));
    assert!(cache_segments(&h).is_empty());
    assert_eq!(
        request(&mut h, get(Class::Cache, b"ssd")),
        Response::NotFound
    );
    assert_eq!(
        request(&mut h, get(Class::Durable, b"durable")),
        Response::Value(b"value".to_vec())
    );
}

#[test]
fn crash_in_each_drain_step_keeps_acknowledged_data_and_drops_cache() {
    for cut in ["Ops", "Cache", "Ckpt"] {
        let mut h = populated();
        if cut == "Ops" {
            h.request(1, 2, put(Class::Durable, b"pending", b"later", 0));
            assert!(h.take_replies().is_empty());
        }
        shutdown(&mut h);
        assert_eq!(h.machine.phase(), Phase::Draining);
        assert!(!chosen(&h.disk).clean);
        match cut {
            "Ops" => assert_eq!(h.pending_len(), 1, "the pending commit write"),
            "Cache" => assert_eq!(h.pending_len(), 2, "the two cache writes"),
            "Ckpt" => {
                assert!(h.step() && h.step(), "complete both C writes");
                for _ in 0..64 {
                    if h.pending_len() != 0 {
                        break;
                    }
                    assert_eq!(request_one(&mut h, Op::Stats), Response::ErrShuttingDown);
                }
                assert!(h.step(), "the checkpoint write");
                assert_eq!(h.pending_len(), 1, "the checkpoint sync");
                assert!(!chosen(&h.disk).clean);
            }
            _ => unreachable!(),
        }
        let mut h = open(h.crash(&mut Rng::new(0), &LOSE_ALL));
        assert!(cache_segments(&h).is_empty(), "{cut}");
        assert_eq!(
            request(&mut h, get(Class::Cache, b"ssd")),
            Response::NotFound,
            "{cut}"
        );
        assert_eq!(
            request(&mut h, get(Class::Durable, b"durable")),
            Response::Value(b"value".to_vec()),
            "{cut}"
        );
    }
}

#[test]
fn one_bad_copy_forces_crash_recovery_even_without_a_new_durable_record() {
    let stopped = stop(populated());
    // The first of the two clean copies: the one that stands in the other place.
    let clean = stopped.read(
        superblock_offset(chosen(&stopped).sb_seq - 1),
        SB_SIZE as u32,
    );
    let mut h = open(stopped);
    put_ok(&mut h, Class::Cache, b"later", b"cache only", 0);
    let dirty = chosen(&h.disk);
    let mut disk = h.crash(&mut Rng::new(0), &LOSE_ALL);
    disk.poke(superblock_offset(dirty.sb_seq - 1), &clean);
    disk.poke(superblock_offset(dirty.sb_seq), &[0; SB_SIZE as usize]);
    assert!(chosen(&disk).clean);
    let mut h = open(disk);
    assert_eq!(h.machine.shard.stats().recover_replayed, 0);
    assert!(cache_segments(&h).is_empty());
    for key in [b"ssd".as_slice(), b"expiry", b"later"] {
        assert_eq!(request(&mut h, get(Class::Cache, key)), Response::NotFound);
    }
}

#[test]
fn fallback_to_clean_copy_replays_newer_durable_writes_in_either_segment() {
    for next in [false, true] {
        for valid_older in [false, true] {
            let mut h = populated();
            if next {
                // One small commit used one block. Eighty-four large commits
                // use 252 more. Two small ones leave just one block at the cut.
                for i in 0..86u32 {
                    let value = [7; VAL_MAX];
                    let len = if i < 84 { VAL_MAX } else { 1 };
                    put_ok(&mut h, Class::Durable, &i.to_le_bytes(), &value[..len], 0);
                }
                assert_eq!(
                    h.machine.shard.segtab().meta(SegId(0)).unwrap().fill,
                    SEG_SIZE - BLOCK
                );
            }
            let old = chosen(&h.disk);
            let at = superblock_offset(old.sb_seq);
            let saved = h.disk.read(at, SB_SIZE as u32);
            let disk = stop(h);
            let clean = chosen(&disk);
            let clean_bytes = disk.read(superblock_offset(clean.sb_seq - 1), SB_SIZE as u32);
            let mut h = open(disk);
            assert_eq!(superblock_offset(chosen(&h.disk).sb_seq), at);

            let value = [91; VAL_MAX];
            put_ok(&mut h, Class::Durable, b"later", &value, 0);
            put_ok(&mut h, Class::Durable, b"durable", b"updated", 0);
            let d0 = h.machine.shard.segtab();
            let first = d0.meta(SegId(0)).unwrap();
            assert_eq!(first.state == SegState::Sealed, next);
            if next {
                let header =
                    decode_seg_header(&h.disk.read(ssd_offset(SegId(0), 0), BLOCK)).unwrap();
                let successor = d0.meta(header.next_seg.unwrap()).unwrap();
                assert_eq!(successor.first_lsn, clean.ckpt_lsn + 1);
            }

            let mut disk = h.crash(&mut Rng::new(0), &LOSE_ALL);
            let zero = [0; SB_SIZE as usize];
            // The other copy keeps the clean superblock.
            disk.poke(superblock_offset(clean.sb_seq - 1), &clean_bytes);
            disk.poke(at, if valid_older { &saved } else { &zero });
            let first = Superblock {
                sb_seq: clean.sb_seq - 1,
                ..clean.clone()
            };
            assert_eq!(chosen(&disk), first);
            let mut h = open(disk);
            assert_eq!(h.machine.shard.stats().recover_replayed, 2);
            assert!(
                cache_segments(&h).is_empty(),
                "next={next}, valid_older={valid_older}"
            );
            assert_eq!(
                request(&mut h, get(Class::Cache, b"ssd")),
                Response::NotFound
            );
            assert_eq!(
                request(&mut h, get(Class::Durable, b"later")),
                Response::Value(value.to_vec())
            );
            assert_eq!(
                request(&mut h, get(Class::Durable, b"durable")),
                Response::Value(b"updated".to_vec())
            );
            h.machine.check_invariants(&h.disk).unwrap();
        }
    }
}

fn edit_checkpoint_entry(disk: &mut SimDisk, kind: u8, edit: impl FnOnce(&mut [u8])) {
    let mut edit = Some(edit);
    edit_checkpoint_entry_where(disk, kind, |body| {
        edit.take().unwrap()(body);
        true
    });
}

fn edit_checkpoint_entry_where(
    disk: &mut SimDisk,
    kind: u8,
    mut edit: impl FnMut(&mut [u8]) -> bool,
) {
    let seg = chosen(disk).ckpt_first_seg.unwrap();
    let offset = ssd_offset(seg, 0);
    let mut bytes = disk.read(offset, SEG_SIZE);
    let mut entry = SEG_HDR as usize;
    loop {
        let len = u32::from_le_bytes(bytes[entry + 4..entry + 8].try_into().unwrap()) as usize;
        let end = entry + 16 + len;
        if bytes[entry] == kind && edit(&mut bytes[entry + 16..end]) {
            let mut crc = Crc32c::new();
            crc.update(&bytes[entry..entry + 12]);
            crc.update(&bytes[entry + 16..end]);
            bytes[entry + 12..entry + 16].copy_from_slice(&crc.finish().to_le_bytes());
            disk.poke(offset, &bytes);
            return;
        }
        assert_ne!(bytes[entry], 5, "entry kind {kind} missing");
        entry = end;
    }
}

#[test]
fn clean_superblock_without_has_cache_is_a_crash_open() {
    let mut disk = stop(populated());
    edit_checkpoint_entry(&mut disk, 4, |state| {
        assert_eq!(state[48], 1, "has_cache");
        state[48] = 0;
    });
    let mut h = open(disk);
    assert_eq!(h.machine.shard.stats().recover_replayed, 0);
    assert_eq!(
        request(&mut h, get(Class::Cache, b"ssd")),
        Response::NotFound
    );
    assert!(cache_segments(&h).is_empty());
}

#[test]
fn warm_open_rebuilds_cache_metadata_allocation_and_expiry() {
    let h = populated();
    let before = cache_segments(&h);
    assert_eq!(before.len(), 2);
    let segs = h.machine.shard.segtab();
    let metadata: Vec<_> = before
        .iter()
        .map(|&seg| {
            let meta = segs.meta(seg).unwrap();
            assert_eq!(meta.state, SegState::Open);
            (
                meta.stream,
                meta.fill,
                meta.rec_total,
                meta.rec_live,
                meta.max_expire,
                meta.seg_seq,
            )
        })
        .collect();
    let expiring = before[metadata.iter().position(|m| m.4 != 0).unwrap()];
    let mut disk = stop(h);
    edit_checkpoint_entry(&mut disk, 3, |table| {
        for entry in table.as_chunks_mut::<32>().0.iter_mut() {
            let seg = SegId(u32::from_le_bytes(entry[..4].try_into().unwrap()));
            if seg == expiring {
                assert_eq!(entry[4], SegState::Sealed as u8);
                entry[4] = SegState::Open as u8;
                entry[16..20].fill(0); // rec_live must come from the index.
            }
        }
    });

    let mut h = open(disk);
    assert_eq!(cache_segments(&h), before);
    for (&seg, expected) in before.iter().zip(metadata) {
        let meta = h.machine.shard.segtab().meta(seg).unwrap();
        assert_eq!(meta.state, SegState::Sealed);
        assert!(meta.image.is_none());
        assert_eq!(
            (
                meta.stream,
                meta.fill,
                meta.rec_total,
                meta.rec_live,
                meta.max_expire,
                meta.seg_seq
            ),
            expected
        );
    }
    spill(&mut h, b'b', [b"next-ssd", b"next-expiry"]);
    let after = cache_segments(&h);
    assert_eq!(after.len(), before.len() + 2);
    assert!(before.iter().all(|seg| after.contains(seg)));
    assert_eq!(
        request(&mut h, get(Class::Cache, b"ssd")),
        Response::Value(b"on disk".to_vec())
    );
    h.machine.check_invariants(&h.disk).unwrap();

    h.clock.wall_s += 3_600;
    assert_eq!(
        request(&mut h, get(Class::Cache, b"expiry")),
        Response::NotFound
    );
    assert!(h.machine.shard.segtab().meta(expiring).is_none());
    assert_eq!(h.machine.shard.stats().cseg_freed_expired, 1);
}

#[test]
fn warm_open_retries_a_read_corrupting_the_durable_prefix_once() {
    let mut h = start(stop(populated()));
    h.machine.flip_once = Some((ssd_offset(SegId(0), 0), SEG_HDR as usize + 40));
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Ready);
    assert!(h.machine.flip_once.is_none());
    assert_eq!(h.machine.shard.stats().read_retries, 1);
    assert_eq!(h.machine.shard.stats().recover_replayed, 0);
    assert_eq!(
        request(&mut h, get(Class::Durable, b"durable")),
        Response::Value(b"value".to_vec())
    );
    h.machine.check_invariants(&h.disk).unwrap();
}

#[test]
fn warm_open_removes_a_slot_whose_cache_segment_is_missing_from_the_table() {
    let h = populated();
    let missing = cache_segments(&h)
        .into_iter()
        .find(|&seg| h.machine.shard.segtab().meta(seg).unwrap().stream == Stream::C(7))
        .unwrap();
    let mut disk = stop(h);
    edit_checkpoint_entry(&mut disk, 3, |table| {
        let entry = table
            .as_chunks_mut::<32>()
            .0
            .iter_mut()
            .find(|entry| u32::from_le_bytes(entry[..4].try_into().unwrap()) == missing.0)
            .unwrap();
        // A D0 entry newer than the replay segment and outside the chain is ignored.
        entry[5] = Stream::D0.code();
    });
    let mut h = open(disk);
    assert!(!cache_segments(&h).contains(&missing));
    assert_eq!(
        request(&mut h, get(Class::Cache, b"ssd")),
        Response::NotFound
    );
    assert_eq!(
        request(&mut h, get(Class::Cache, b"expiry")),
        Response::Value(b"on disk".to_vec())
    );
    h.machine.check_invariants(&h.disk).unwrap();
}

#[test]
fn expired_cache_is_hidden_and_reclaimed_only_after_ready() {
    let mut h = populated();
    h.clock.wall_s += 3600;
    // The drain has no pending operation, so it freezes C before the next tick.
    let disk = stop(h);
    let mut h = start(disk); // Raw time has gone back below the expiry.
    while h.machine.phase() == Phase::Booting {
        assert_eq!(h.machine.shard.stats().ssd_reads_bg, 0);
        assert!(h.step());
    }
    assert_eq!(h.machine.phase(), Phase::Ready);
    assert_eq!(h.pending_len(), 1, "whole-segment expiry read");
    h.request(1, 1, get(Class::Cache, b"expiry"));
    assert_eq!(h.pending_len(), 2, "GET also needs the record");
    assert!(h.step_at(1), "finish the GET before the expiry read");
    assert_eq!(h.take_replies(), [(1, 1, Response::NotFound)]);
    assert_eq!(h.machine.shard.stats().cseg_freed_expired, 0);
    h.run_until_idle();
    assert_eq!(h.machine.shard.stats().cseg_freed_expired, 1);
    assert_eq!(
        request(&mut h, get(Class::Cache, b"ssd")),
        Response::Value(b"on disk".to_vec())
    );
}

#[test]
fn review_foreign_copy_cannot_confirm_clean() {
    let stopped = stop(populated());
    let clean = chosen(&stopped);
    let clean_bytes = stopped.read(superblock_offset(clean.sb_seq - 1), SB_SIZE as u32);
    let mut h = open(stopped);
    put_ok(&mut h, Class::Cache, b"second", b"run", 0);
    let mut other = chosen(&h.disk);
    let at = superblock_offset(other.sb_seq);
    other.sb_seq = clean.sb_seq - 2;
    other.epoch -= 1;
    other.store_id[0] ^= 1;
    let mut bytes = [0; SB_SIZE as usize];
    emberkv_core::superblock::encode_superblock(&other, &mut bytes);
    let mut disk = h.crash(&mut Rng::new(0), &LOSE_ALL);
    disk.poke(at, &bytes);
    disk.poke(superblock_offset(clean.sb_seq - 1), &clean_bytes);
    assert!(chosen(&disk).clean);
    let mut h = open(disk);
    assert!(cache_segments(&h).is_empty());
    assert_eq!(
        request(&mut h, get(Class::Cache, b"ssd")),
        Response::NotFound
    );
    assert_eq!(
        request(&mut h, get(Class::Durable, b"durable")),
        Response::Value(b"value".to_vec())
    );
}

#[test]
fn review_exhausted_next_segment_sequence_cannot_panic_on_shutdown() {
    let mut disk = stop(populated());
    edit_checkpoint_entry(&mut disk, 4, |state| {
        state[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
    });
    let mut h = start(disk);
    h.run_until_idle();
    if h.machine.phase() == Phase::Ready {
        shutdown(&mut h);
        h.run_until_idle();
    }
    assert_eq!(h.machine.phase(), Phase::Stopped);
    assert!(h.action_log().last().unwrap().starts_with("Fatal"));
}

#[test]
fn review_future_checkpoint_epoch_cannot_hide_acknowledged_data() {
    let mut h = open(stop(populated()));
    put_ok(&mut h, Class::Durable, b"later", b"acked", 0);
    let mut disk = h.crash(&mut Rng::new(0), &LOSE_ALL);
    let sb = chosen(&disk);
    let future = sb.epoch + 1;
    edit_checkpoint_entry(&mut disk, 4, |state| {
        state[52..56].copy_from_slice(&future.to_le_bytes());
    });
    let mut h = start(disk);
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Stopped);
    assert!(h.action_log().last().unwrap().contains("checkpoint epoch"));
    assert!(h
        .action_log()
        .iter()
        .all(|a| !a.starts_with("Write") && !a.starts_with("Trim")));
    assert_eq!(chosen(&h.disk), sb);
}

#[test]
fn review_cache_record_count_must_cover_restored_slots() {
    let mut disk = stop(populated());
    edit_checkpoint_entry(&mut disk, 3, |table| {
        let e = table
            .as_chunks_mut::<32>()
            .0
            .iter_mut()
            .find(|e| e[5] == Stream::C(7).code())
            .unwrap();
        e[12..16].fill(0);
    });
    let mut h = open(disk);
    assert!(cache_segments(&h).is_empty());
    assert_eq!(
        request(&mut h, get(Class::Cache, b"ssd")),
        Response::NotFound
    );
}

#[test]
fn review_duplicate_cache_sequences_cannot_be_restored() {
    let mut disk = stop(populated());
    edit_checkpoint_entry(&mut disk, 3, |table| {
        let mut entries = table
            .as_chunks_mut::<32>()
            .0
            .iter_mut()
            .filter(|e| matches!(Stream::from_code(e[5]), Some(Stream::C(_))));
        let seq = entries.next().unwrap()[24..32].to_vec();
        entries.next().unwrap()[24..32].copy_from_slice(&seq);
    });
    let h = open(disk);
    assert!(cache_segments(&h).is_empty());
}

#[test]
fn review_cache_slot_cannot_read_across_a_segment_boundary() {
    use emberkv_core::types::Addr;

    let mut disk = stop(populated());
    let mut target = SegId(0);
    edit_checkpoint_entry(&mut disk, 3, |table| {
        let row = table
            .as_chunks_mut::<32>()
            .0
            .iter_mut()
            .find(|e| e[5] == Stream::C(7).code())
            .unwrap();
        target = SegId(u32::from_le_bytes(row[..4].try_into().unwrap()));
        row[8..12].copy_from_slice(&SEG_SIZE.to_le_bytes());
    });
    edit_checkpoint_entry_where(&mut disk, 1, |page| {
        // formats.md section 4: the address uses bits 0..40, the span 59..61.
        const ADDR_MASK: u64 = (1 << 40) - 1;
        for bucket in page.as_chunks_mut::<64>().0 {
            for word in bucket[..56].as_chunks_mut::<8>().0 {
                let slot = u64::from_le_bytes(*word);
                let Some(addr) = Addr::from_raw(slot & ADDR_MASK) else {
                    continue;
                };
                if addr.seg() == target {
                    let addr = Addr::new(target, SEG_SIZE - BLOCK).unwrap();
                    let metadata = slot & !(ADDR_MASK | (3 << 59));
                    *word = (metadata | addr.raw() | (3 << 59)).to_le_bytes();
                    return true;
                }
            }
        }
        false
    });
    let mut h = open(disk);
    assert!(cache_segments(&h).is_empty());
    assert_eq!(
        request(&mut h, get(Class::Cache, b"ssd")),
        Response::NotFound
    );
    assert_eq!(
        request(&mut h, get(Class::Durable, b"durable")),
        Response::Value(b"value".to_vec())
    );
}

#[test]
fn review_replay_chain_sequence_cannot_overflow() {
    use emberkv_core::record::encode_seg_header;

    let mut disk = stop(populated());
    let mut replay = SegId(0);
    edit_checkpoint_entry(&mut disk, 4, |state| {
        replay = SegId(u32::from_le_bytes(state[24..28].try_into().unwrap()));
        state[56..64].copy_from_slice(&u64::MAX.to_le_bytes());
    });
    let at = ssd_offset(replay, 0);
    let mut bytes = disk.read(at, SEG_HDR);
    let mut header = decode_seg_header(&bytes).unwrap();
    assert!(header.next_seg.is_some());
    header.chain_seq = u64::MAX;
    encode_seg_header(&header, &mut bytes);
    disk.poke(at, &bytes);

    let mut h = start(disk);
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Stopped);
    assert!(h.action_log().last().unwrap().starts_with("Fatal"));
}

#[test]
fn review_replay_lsn_cannot_overflow() {
    use emberkv_core::record::{encode, RecordCrc, RecordSpec};
    use emberkv_core::superblock::encode_superblock;

    let mut disk = stop(populated());
    let mut sb = chosen(&disk);
    sb.ckpt_lsn = u64::MAX - 1;
    let mut replay_at = 0;
    edit_checkpoint_entry(&mut disk, 4, |state| {
        state[..8].copy_from_slice(&sb.ckpt_lsn.to_le_bytes());
        state[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
        let seg = SegId(u32::from_le_bytes(state[24..28].try_into().unwrap()));
        let off = u32::from_le_bytes(state[28..32].try_into().unwrap());
        replay_at = ssd_offset(seg, off);
    });
    let mut bytes = [0; SB_SIZE as usize];
    encode_superblock(&sb, &mut bytes);
    disk.poke(superblock_offset(sb.sb_seq), &bytes);
    let crc = RecordCrc::new(u64::from_le_bytes(sb.store_id[..8].try_into().unwrap()));
    let len = encode(
        &RecordSpec {
            class: Class::Durable,
            key: b"last",
            value: b"value",
            lsn: u64::MAX,
            epoch: sb.epoch,
            expire_at: 0,
            tombstone: false,
            home: None,
        },
        &crc,
        &mut bytes,
    );
    disk.poke(replay_at, &bytes[..len as usize]);

    let mut h = start(disk);
    h.run_until_idle();
    assert_eq!(h.machine.phase(), Phase::Stopped);
    assert!(h.action_log().last().unwrap().starts_with("Fatal"));
}

#[test]
fn review_checkpoint_index_must_fit_on_disk_before_allocation() {
    use emberkv_core::superblock::{decode_superblock, encode_superblock};

    let mut disk = stop(populated());
    // A 64 MiB bucket array can't have a checkpoint on a 64 MiB data area.
    for offset in [0, SB_SIZE] {
        let mut bytes: [u8; SB_SIZE as usize] =
            disk.read(offset, SB_SIZE as u32).try_into().unwrap();
        let mut sb = decode_superblock(&bytes).unwrap();
        sb.nbuckets = 1_048_576;
        encode_superblock(&sb, &mut bytes);
        disk.poke(offset, &bytes);
    }
    let mut h = start(disk);
    assert!(h.step());
    assert!(h.step());
    assert_eq!(h.machine.phase(), Phase::Stopped);
    assert!(h.action_log().last().unwrap().contains("cannot fit"));
}

#[test]
fn review_conflicting_bucket_counts_stop_before_allocating_without_checkpoint() {
    use emberkv_core::superblock::encode_superblock;

    let mut disk = new_disk();
    let mut sb = chosen(&disk);
    assert!(sb.ckpt_first_seg.is_none());
    sb.nbuckets = 1_048_576;
    let mut bytes = [0; SB_SIZE as usize];
    encode_superblock(&sb, &mut bytes);
    disk.poke(superblock_offset(sb.sb_seq), &bytes);
    let mut h = start(disk);
    assert!(h.step());
    assert!(h.step());
    assert_eq!(h.machine.phase(), Phase::Stopped);
    assert!(h.action_log().last().unwrap().contains("index size"));
}
