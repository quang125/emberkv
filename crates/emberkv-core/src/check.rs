//! Structural checks of a shard (`docs/sim.md` section 6.4).
//!
//! `check_invariants` is the full check and `check_quick` the light one; both
//! read the RAM images directly and share their walk, and differ only in what
//! they read of each record. Stage 2 checks:
//!
//! - INV-7: every slot points at a valid record, in a segment that is not
//!   `Free` or `Reserved`, whose key hashes to the slot's bucket, tag and group;
//! - INV-8: no two slots point at records of the same (group, key);
//! - INV-15: the RAM segments in use, counted from the segment table, are each in
//!   exactly one place (open, queued, walked or parked), match the counter, and
//!   do not exceed `ram_segs`.
//!
//! Every error string starts with the id of the invariant, as `INV-7: ...`.
//! Whatever structural invariant a later stage adds goes into both checks.

use std::collections::{BTreeMap, BTreeSet};

use crate::api::DiskView;
use crate::consts::{KEY_MAX, KEY_MIN, REC_ALIGN, REC_HDR, SEG_SIZE, VAL_MAX};
use crate::ops::key_hash_of;
use crate::record::encoded_len;
use crate::segtab::{SegImage, SegState};
use crate::shard::Shard;
use crate::types::{Class, SegId, Slot, Stream};

// ---------------------------------------------------------------------------
// Record header, as `check_quick` reads it (`docs/formats.md` section 6)
// ---------------------------------------------------------------------------

// `record.rs` keeps the layout private and its `decode` computes the CRC over
// the whole record, which the quick check must not do, so the few header
// fields the quick check reads are named here. The test
// `quick_head_agrees_with_encode` ties them to `record::encode`.
const HEAD_TOTAL_LEN: usize = 4;
const HEAD_KEY_LEN: usize = 20;
const HEAD_FLAGS: usize = 22;
const HEAD_VER: usize = 23;
const HEAD_VAL_LEN: usize = 24;
/// Size of the fixed header and of the shortest record: header, one key byte,
/// padding.
const HEAD_MIN: usize = (REC_HDR as usize + KEY_MIN).next_multiple_of(REC_ALIGN as usize);
/// Value of `ver` in every record.
const HEAD_VERSION: u8 = 1;
/// `flags` bit 0: durable group.
const FLAG_DURABLE: u8 = 1 << 0;
/// `flags` bit 2: hot copy, whose key follows an 8-byte `home`.
const FLAG_HOT_COPY: u8 = 1 << 2;
/// `flags` bits with a meaning (bit 1 is the delete record); the rest are reserved.
const FLAGS_KNOWN: u8 = FLAG_DURABLE | (1 << 1) | FLAG_HOT_COPY;
/// Size of the `home` field of a hot copy.
const HOME_LEN: usize = 8;

const _: () = assert!(HEAD_MIN == 40);
const _: () = assert!(HEAD_KEY_LEN + 2 <= HEAD_FLAGS && HEAD_VAL_LEN + 4 <= HEAD_MIN);

/// What the checks keep of a record: its group and key, borrowed from the image.
type Found<'a> = (Class, &'a [u8]);

/// How much of each record a check reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Depth {
    /// Header and key only; no value, no CRC.
    Quick,
    /// The record as `record::decode` checks it, CRC included.
    Full,
}

/// Full structural check. The disk is not read in stage 2: every record is in RAM.
pub fn check_invariants(shard: &Shard, _disk: &dyn DiskView) -> Result<(), String> {
    check(shard, Depth::Full)
}

/// Light check: the same invariants, reading only the header and key of each record.
pub fn check_quick(shard: &Shard, _disk: &dyn DiskView) -> Result<(), String> {
    check(shard, Depth::Quick)
}

fn check(shard: &Shard, depth: Depth) -> Result<(), String> {
    check_ram_budget(shard)?;
    check_slots(shard, depth)?;
    check_ram_places(shard)
}

/// INV-15, counted as `docs/architecture.md` section 8.1 says: the RAM
/// segments really in use are the entries of the segment table, and each one is
/// in exactly one place (the open `RAM_NEW` or `RAM_HOT` segment, a queue of
/// sealed segments, the segment eviction is walking, or a parked one). Their
/// number is the counter `ram_used` and is at most `ram_segs`. An id in a
/// queue whose segment is free (freed twice), a segment in two places, and a
/// segment in use that is nowhere (leaked) are errors.
fn check_ram_budget(shard: &Shard) -> Result<(), String> {
    let ram_segs = shard.cfg.ram_segs;
    let counter = shard.segs.ram_used();
    if counter > ram_segs {
        return Err(format!(
            "INV-15: {counter} RAM segments in use, ram_segs is {ram_segs}"
        ));
    }
    let in_use = shard.segs.ram_ids_in_use();
    let real = u32::try_from(in_use.len()).unwrap_or(u32::MAX);
    if real > ram_segs {
        return Err(format!(
            "INV-15: {real} RAM segments in use, ram_segs is {ram_segs}"
        ));
    }
    if real != counter {
        return Err(format!(
            "INV-15: {real} RAM segments in the table, the counter says {counter}"
        ));
    }

    let places = ram_places(shard);
    let mut seen: BTreeMap<SegId, &'static str> = BTreeMap::new();
    for &(seg, what, _) in &places {
        if let Some(prev) = seen.insert(seg, what) {
            return Err(format!(
                "INV-15: segment {:#x} is in two places: {prev} and {what}",
                seg.0
            ));
        }
        if shard.segs.meta(seg).is_none() {
            return Err(format!(
                "INV-15: {what} holds segment {:#x}, which is free",
                seg.0
            ));
        }
    }
    if let Some(&leak) = in_use.iter().find(|s| !seen.contains_key(s)) {
        return Err(format!(
            "INV-15: segment {:#x} is in use but is in no queue and is not open, walked or parked",
            leak.0
        ));
    }
    Ok(())
}

/// What a segment in a place must be: `Some((state, stream))`, or `None` for a
/// segment eviction holds, which is `Sealed` whatever its stream.
type Want = Option<(SegState, Stream)>;

/// Every place that holds a RAM segment id: the open segments, the queues of
/// sealed segments, the segment eviction is walking and the parked ones. The
/// open segments are `Open`, everything else `Sealed`; the new area holds
/// `RAM_NEW` segments and the hot area `RAM_HOT` ones (later stages add the D0
/// images to the new area).
fn ram_places(shard: &Shard) -> Vec<(SegId, &'static str, Want)> {
    let mut v: Vec<(SegId, &'static str, Want)> = Vec::new();
    if let Some(seg) = shard.open_new {
        v.push((
            seg,
            "the open RAM_NEW segment",
            Some((SegState::Open, Stream::RamNew)),
        ));
    }
    if let Some(seg) = shard.open_hot {
        v.push((
            seg,
            "the open RAM_HOT segment",
            Some((SegState::Open, Stream::RamHot)),
        ));
    }
    for seg in shard.new_area.ids() {
        v.push((
            seg,
            "the new area",
            Some((SegState::Sealed, Stream::RamNew)),
        ));
    }
    for seg in shard.hot_area.ids() {
        v.push((
            seg,
            "the hot area",
            Some((SegState::Sealed, Stream::RamHot)),
        ));
    }
    if let Some(cursor) = shard.evict.cursor.as_ref() {
        v.push((cursor.seg, "the eviction cursor", None));
    }
    for parked in &shard.evict.parked {
        v.push((parked.seg, "the parked segments", None));
    }
    v
}

/// INV-15, second part: each segment is in a place that fits its state and
/// stream. Runs after the slot checks, so a slot into a segment of the wrong
/// state is reported as INV-7 first.
fn check_ram_places(shard: &Shard) -> Result<(), String> {
    for (seg, what, want) in ram_places(shard) {
        let Some(meta) = shard.segs.meta(seg) else {
            continue; // `check_ram_budget` reported it.
        };
        let fits = match want {
            Some((state, stream)) => meta.state == state && meta.stream == stream,
            None => meta.state == SegState::Sealed,
        };
        if !fits {
            return Err(format!(
                "INV-15: {what} holds segment {:#x}, which is {:?} of stream {:?}",
                seg.0, meta.state, meta.stream
            ));
        }
    }
    Ok(())
}

/// INV-7 for every slot, and INV-8 across them.
fn check_slots(shard: &Shard, depth: Depth) -> Result<(), String> {
    let mut slots: Vec<(u32, Slot)> = Vec::new();
    shard
        .index
        .for_each_slot(|bucket, slot| slots.push((bucket, slot)));
    let mut keys: BTreeSet<(u8, &[u8])> = BTreeSet::new();
    for (bucket, slot) in slots {
        let (class, key) = check_slot(shard, depth, bucket, slot)?;
        if !keys.insert((class.code(), key)) {
            return Err(format!(
                "INV-8: two slots point at records of {class:?} key {} (one is {})",
                show(key),
                describe(bucket, slot)
            ));
        }
    }
    Ok(())
}

/// INV-7 for one slot, found in primary bucket `bucket`. Returns the group and
/// key of the record it points at.
fn check_slot(shard: &Shard, depth: Depth, bucket: u32, slot: Slot) -> Result<Found<'_>, String> {
    let fail = |why: String| format!("INV-7: {}: {why}", describe(bucket, slot));
    let addr = slot.addr();
    let Some(meta) = shard.segs.meta(addr.seg()) else {
        return Err(fail("its segment is free or unknown".to_string()));
    };
    if matches!(meta.state, SegState::Free | SegState::Reserved) {
        return Err(fail(format!("its segment is {:?}", meta.state)));
    }
    let Some(image) = meta.image.as_ref() else {
        return Err(fail("its segment has no image".to_string()));
    };
    let (class, key) = match depth {
        Depth::Quick => read_head(image_bytes(image), addr.offset(), meta.fill).map_err(fail)?,
        Depth::Full => match shard.segs.read(addr) {
            Some(Ok(rec)) => {
                if addr
                    .offset()
                    .checked_add(rec.total_len)
                    .is_none_or(|end| end > meta.fill)
                {
                    return Err(fail(format!(
                        "the record ends past the {} bytes appended to its segment",
                        meta.fill
                    )));
                }
                (rec.class, rec.key)
            }
            Some(Err(e)) => return Err(fail(format!("the record is not valid: {e:?}"))),
            None => return Err(fail("its segment has no image".to_string())),
        },
    };
    if class != slot.class() {
        return Err(fail(format!("the record is of group {class:?}")));
    }
    let h = key_hash_of(shard.cfg.hash_seed, slot.class(), key);
    let (want_bucket, want_tag) = (h.bucket(shard.cfg.nbuckets), h.tag());
    if (want_bucket, want_tag) != (bucket, slot.tag()) {
        return Err(fail(format!(
            "the key {} hashes to bucket {want_bucket}, tag {want_tag:#06x}",
            show(key)
        )));
    }
    Ok((class, key))
}

/// The header checks of `check_quick` on the record at `offset` of a segment
/// image with `fill` bytes appended: length, `ver`, reserved bits, limits and
/// the length formula. Returns the record's group and key.
fn read_head(image: &[u8], offset: u32, fill: u32) -> Result<Found<'_>, String> {
    let start = usize::try_from(offset).map_err(|_| "offset out of range".to_string())?;
    let rest = image.get(start..).unwrap_or_default();
    let Some(hdr) = rest.first_chunk::<HEAD_MIN>() else {
        return Err("the header is outside the image".to_string());
    };
    let total_len = u32_at(hdr, HEAD_TOTAL_LEN);
    let end = offset.checked_add(total_len);
    if !total_len.is_multiple_of(REC_ALIGN)
        || (total_len as usize) < HEAD_MIN
        || end.is_none_or(|end| end > SEG_SIZE.min(fill))
    {
        return Err(format!(
            "total_len {total_len} is not a length of a record appended before {fill}"
        ));
    }
    if hdr[HEAD_VER] != HEAD_VERSION {
        return Err(format!("ver is {}", hdr[HEAD_VER]));
    }
    let flags = hdr[HEAD_FLAGS];
    if flags & !FLAGS_KNOWN != 0 {
        return Err(format!("reserved flag bits are set ({flags:#04x})"));
    }
    let hot = flags & FLAG_HOT_COPY != 0;
    let key_len = usize::from(u16_at(hdr, HEAD_KEY_LEN));
    let val_len = usize::try_from(u32_at(hdr, HEAD_VAL_LEN)).unwrap_or(usize::MAX);
    if !(KEY_MIN..=KEY_MAX).contains(&key_len)
        || val_len > VAL_MAX
        || encoded_len(key_len, val_len, hot) != total_len
    {
        return Err(format!(
            "key_len {key_len} and val_len {val_len} do not fit total_len {total_len}"
        ));
    }
    let key_at = REC_HDR as usize + if hot { HOME_LEN } else { 0 };
    let Some(key) = rest.get(key_at..key_at + key_len) else {
        return Err("the key is outside the image".to_string());
    };
    let class = if flags & FLAG_DURABLE != 0 {
        Class::Durable
    } else {
        Class::Cache
    };
    Ok((class, key))
}

/// The bytes of a segment image; byte 0 is byte 0 of the segment.
fn image_bytes(image: &SegImage) -> &[u8] {
    match image {
        SegImage::Mutable(buf) => buf.as_slice(),
        SegImage::Frozen(buf) => buf.as_slice(),
    }
}

/// A slot for an error message.
fn describe(bucket: u32, slot: Slot) -> String {
    format!(
        "slot of bucket {bucket}, tag {:#06x}, group {:?}, address {:#x}",
        slot.tag(),
        slot.class(),
        slot.addr().raw()
    )
}

/// Most key bytes an error message shows.
const SHOWN_KEY_LEN: usize = 24;

/// A key for an error message: its first bytes as text, and its length.
fn show(key: &[u8]) -> String {
    let head = &key[..key.len().min(SHOWN_KEY_LEN)];
    format!("{:?} ({} bytes)", String::from_utf8_lossy(head), key.len())
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Event, Machine, Op, Response};
    use crate::consts::{RAM_SEGS_MIN, RAM_SEG_BASE};
    use crate::ops::probe_of;
    use crate::record::{encode, RecordSpec};
    use crate::shard::testkit::*;
    use crate::types::{Addr, SegId};

    /// Disk view for the checks; stage 2 never reads it.
    struct NoDisk;

    impl DiskView for NoDisk {
        fn read_at(&self, _offset: u64, len: usize) -> Vec<u8> {
            vec![0; len]
        }

        fn is_stable(&self, _offset: u64, _len: usize) -> bool {
            false
        }
    }

    fn full(rig: &Rig) -> Result<(), String> {
        Machine::check_invariants(&rig.shard, &NoDisk)
    }

    fn quick(rig: &Rig) -> Result<(), String> {
        Machine::check_quick(&rig.shard, &NoDisk)
    }

    fn both(rig: &Rig) -> (Result<(), String>, Result<(), String>) {
        (full(rig), quick(rig))
    }

    fn key(i: u32) -> Vec<u8> {
        format!("key-{i}").into_bytes()
    }

    fn value(i: u32, len: usize) -> Vec<u8> {
        (0..len).map(|j| (i as u8).wrapping_add(j as u8)).collect()
    }

    fn probe(key: &[u8]) -> crate::index::Probe {
        probe_of(key_hash_of(SEED, Class::Cache, key), Class::Cache)
    }

    /// The only slot of `key`'s chain whose record holds `key`.
    fn slot_of(rig: &Rig, key: &[u8]) -> Slot {
        let found: Vec<Slot> = rig
            .shard
            .index
            .candidates(probe(key))
            .iter()
            .filter(|s| matches!(rig.shard.segs.read(s.addr()), Some(Ok(r)) if r.key == key))
            .collect();
        assert_eq!(found.len(), 1, "slots of {key:?}");
        found[0]
    }

    /// A rig with `n` keys written.
    fn rig_with(n: u32) -> Rig {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        for i in 0..n {
            assert_eq!(rig.put(&key(i), &value(i, 300), 0), Response::Ok);
        }
        rig
    }

    /// Mutable bytes of the image of `seg`.
    fn image_mut(rig: &mut Rig, seg: SegId) -> &mut [u8] {
        match rig.shard.segs.meta_mut(seg).and_then(|m| m.image.as_mut()) {
            Some(SegImage::Mutable(buf)) => buf.as_mut_slice(),
            other => panic!("no mutable image for {seg:?}: {other:?}"),
        }
    }

    fn starts_with(r: &Result<(), String>, inv: &str) {
        match r {
            Err(e) => assert!(
                e.starts_with(&format!("{inv}: ")),
                "expected {inv}, got {e:?}"
            ),
            Ok(()) => panic!("expected {inv}, got Ok"),
        }
    }

    // Acceptance 6 (all three checks): fine shards pass both checks.
    #[test]
    fn a_sound_shard_passes_both_checks() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        assert_eq!(both(&rig), (Ok(()), Ok(())));
        for i in 0..40 {
            assert_eq!(
                rig.put(&key(i), &value(i, 100 + i as usize), 5),
                Response::Ok
            );
        }
        assert_eq!(rig.del(&key(3)), Response::Ok);
        assert_eq!(rig.put(&key(4), b"again", 0), Response::Ok);
        assert_eq!(both(&rig), (Ok(()), Ok(())));
    }

    // Acceptance 6: a slot into a segment with no image.
    #[test]
    fn a_slot_into_a_free_segment_is_inv_7() {
        let mut rig = rig_with(3);
        let free = SegId(RAM_SEG_BASE + RAM_SEGS_MIN - 1);
        assert!(rig.shard.segs.meta(free).is_none());
        let addr = Addr::new(free, 64).expect("address");
        rig.shard
            .index
            .insert(probe(b"ghost"), addr, 0, 0)
            .expect("room");
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(f, q, "the quick check says the same");
    }

    // The same for a segment id that is not a RAM segment at all.
    #[test]
    fn a_slot_into_an_ssd_segment_is_inv_7() {
        let mut rig = rig_with(3);
        let addr = Addr::new(SegId(5), 64).expect("address");
        rig.shard
            .index
            .insert(probe(b"ghost"), addr, 0, 0)
            .expect("room");
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        starts_with(&q, "INV-7");
    }

    // A slot into a segment that is `Reserved`, whatever it holds.
    #[test]
    fn a_slot_into_a_reserved_segment_is_inv_7() {
        let mut rig = rig_with(3);
        let seg = slot_of(&rig, &key(0)).addr().seg();
        rig.shard.segs.meta_mut(seg).expect("segment").state = SegState::Reserved;
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(f, q);
        // Sealed and open segments are fine (a sealed one is in the new area).
        rig.shard.segs.meta_mut(seg).expect("segment").state = SegState::Open;
        assert_eq!(both(&rig), (Ok(()), Ok(())), "Open");
        rig.shard.segs.meta_mut(seg).expect("segment").state = SegState::Sealed;
        assert_eq!(rig.shard.open_new, Some(seg));
        rig.shard.open_new = None;
        rig.shard.new_area.push_back(seg);
        assert_eq!(both(&rig), (Ok(()), Ok(())), "Sealed");
    }

    // A slot past the bytes appended to its segment, where nothing was written.
    #[test]
    fn a_slot_past_the_fill_is_inv_7() {
        let mut rig = rig_with(3);
        let seg = slot_of(&rig, &key(0)).addr().seg();
        let fill = rig.shard.segs.meta(seg).expect("segment").fill;
        let addr = Addr::new(seg, fill).expect("address");
        rig.shard
            .index
            .insert(probe(b"ghost"), addr, 0, 0)
            .expect("room");
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        starts_with(&q, "INV-7");
    }

    // A record that ends past the fill is refused even though it decodes: put
    // a valid record where the open segment has nothing appended.
    #[test]
    fn a_valid_record_past_the_fill_is_inv_7() {
        let mut rig = rig_with(2);
        let seg = slot_of(&rig, &key(0)).addr().seg();
        let fill = rig.shard.segs.meta(seg).expect("segment").fill;
        let spec = RecordSpec {
            lsn: 0,
            epoch: 0,
            expire_at: 0,
            class: Class::Cache,
            tombstone: false,
            home: None,
            key: b"stray",
            value: b"v",
        };
        encode(&spec, &mut image_mut(&mut rig, seg)[fill as usize..]);
        let addr = Addr::new(seg, fill).expect("address");
        rig.shard
            .index
            .insert(probe(b"stray"), addr, 0, 0)
            .expect("room");
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        starts_with(&q, "INV-7");
        // Once the segment says it holds the record, the slot is fine.
        let len = encoded_len(5, 1, false);
        rig.shard.segs.meta_mut(seg).expect("segment").fill = fill + len;
        assert_eq!(both(&rig), (Ok(()), Ok(())));
    }

    // Acceptance 6: a second slot for one key.
    #[test]
    fn a_second_slot_for_a_key_is_inv_8() {
        let mut rig = rig_with(3);
        let slot = slot_of(&rig, &key(1));
        rig.shard
            .index
            .insert(probe(&key(1)), slot.addr(), 0, 0)
            .expect("room");
        let (f, q) = both(&rig);
        starts_with(&f, "INV-8");
        assert_eq!(f, q);
    }

    // Two slots at two records of one key: the older record is still valid.
    #[test]
    fn two_records_of_one_key_are_inv_8() {
        let mut rig = rig_with(3);
        let old = slot_of(&rig, &key(1)).addr();
        // Append a second record of the key, and a slot for it, leaving the old slot.
        let spec = RecordSpec {
            lsn: 0,
            epoch: 0,
            expire_at: 0,
            class: Class::Cache,
            tombstone: false,
            home: None,
            key: &key(1),
            value: b"newer",
        };
        let seg = old.seg();
        let new = rig.shard.segs.append(seg, &spec).expect("room");
        rig.shard
            .index
            .insert(probe(&key(1)), new, 0, 0)
            .expect("room");
        let (f, q) = both(&rig);
        starts_with(&f, "INV-8");
        assert_eq!(f, q);
    }

    // The same key text in the other group is another key.
    #[test]
    fn the_same_bytes_in_two_groups_are_two_keys() {
        let mut rig = rig_with(1);
        let spec = RecordSpec {
            lsn: 1,
            epoch: 0,
            expire_at: 0,
            class: Class::Durable,
            tombstone: false,
            home: None,
            key: &key(0),
            value: b"durable",
        };
        let seg = slot_of(&rig, &key(0)).addr().seg();
        let addr = rig.shard.segs.append(seg, &spec).expect("room");
        let p = probe_of(key_hash_of(SEED, Class::Durable, &key(0)), Class::Durable);
        rig.shard.index.insert(p, addr, 0, 0).expect("room");
        assert_eq!(both(&rig), (Ok(()), Ok(())));
    }

    // A slot whose tag, bucket or group is not the record's.
    #[test]
    fn a_slot_that_does_not_match_its_record_hash_is_inv_7() {
        let rig_and_slot = |tag_delta: u16, hm_delta: u32, class: Class| {
            let mut rig = rig_with(3);
            let slot = slot_of(&rig, &key(2));
            let mut p = probe(&key(2));
            assert!(rig.shard.index.remove(p, slot.addr()));
            p.tag = p.tag.wrapping_add(tag_delta);
            p.hm = p.hm.wrapping_add(hm_delta);
            p.class = class;
            rig.shard.index.insert(p, slot.addr(), 0, 0).expect("room");
            rig
        };
        // Control: the same steps with nothing changed.
        let rig = rig_and_slot(0, 0, Class::Cache);
        assert_eq!(both(&rig), (Ok(()), Ok(())));
        // A tag that is not the key's.
        let rig = rig_and_slot(1, 0, Class::Cache);
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(f, q);
        // A bucket that is not the key's: move `hm` by a whole bucket or more.
        let rig = rig_and_slot(0, u32::MAX / 3, Class::Cache);
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(f, q);
        // A group that is not the record's.
        let rig = rig_and_slot(0, 0, Class::Durable);
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(f, q);
    }

    // A slot at a record of another key with the same tag and bucket would
    // pass the hash test only if the key hashed there; here it does not.
    #[test]
    fn a_slot_moved_to_another_keys_record_is_inv_7() {
        let mut rig = rig_with(4);
        let (a, b) = (slot_of(&rig, &key(0)), slot_of(&rig, &key(1)));
        let p = probe(&key(0));
        assert!(rig.shard.index.replace(p, a.addr(), b.addr(), 0));
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(f, q);
    }

    // Acceptance 6: a flipped bit in a value is seen by the CRC of the full
    // check only.
    #[test]
    fn a_flipped_value_bit_is_inv_7_for_the_full_check_only() {
        let mut rig = rig_with(3);
        let addr = slot_of(&rig, &key(1)).addr();
        let (value_at, _) = {
            let rec = rig.shard.segs.read(addr).expect("image").expect("valid");
            let at = addr.offset() as usize + REC_HDR as usize + rec.key.len();
            (at, rec.value.len())
        };
        image_mut(&mut rig, addr.seg())[value_at + 7] ^= 0x10;
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(q, Ok(()), "the quick check reads no value and no CRC");
        // The same for the CRC field itself.
        let mut rig = rig_with(3);
        let addr = slot_of(&rig, &key(1)).addr();
        image_mut(&mut rig, addr.seg())[addr.offset() as usize] ^= 1;
        let (f, q) = both(&rig);
        starts_with(&f, "INV-7");
        assert_eq!(q, Ok(()));
    }

    /// Runs `damage` on the header of the record of `key(1)` and returns both
    /// checks. The segment is taken to be full, so that the room appended to it
    /// does not hide what the header says (`a_slot_past_the_fill_is_inv_7` has that).
    fn after_damage(damage: impl FnOnce(&mut [u8])) -> (Result<(), String>, Result<(), String>) {
        let mut rig = rig_with(3);
        let addr = slot_of(&rig, &key(1)).addr();
        let at = addr.offset() as usize;
        damage(&mut image_mut(&mut rig, addr.seg())[at..at + 64]);
        rig.shard.segs.meta_mut(addr.seg()).expect("segment").fill = SEG_SIZE;
        both(&rig)
    }

    /// A change to the bytes of a record header and its key.
    type Damage = fn(&mut [u8]);

    // The header fields the quick check reads, one by one: each damage is
    // seen by both checks (the full one through `decode` or the key hash).
    #[test]
    fn the_quick_check_reads_every_header_field_it_names() {
        let damages: [(&str, Damage); 9] = [
            ("total_len not a multiple of 8", |h| h[HEAD_TOTAL_LEN] ^= 1),
            ("total_len below the minimum", |h| {
                h[HEAD_TOTAL_LEN..HEAD_TOTAL_LEN + 4].copy_from_slice(&8u32.to_le_bytes());
            }),
            ("total_len too long for its fields", |h| {
                h[HEAD_TOTAL_LEN + 1] ^= 1;
            }),
            ("ver", |h| h[HEAD_VER] = 2),
            ("a reserved flag bit", |h| h[HEAD_FLAGS] |= 1 << 7),
            ("key_len zero", |h| {
                h[HEAD_KEY_LEN..HEAD_KEY_LEN + 2].copy_from_slice(&0u16.to_le_bytes());
            }),
            ("key_len past the limit", |h| {
                h[HEAD_KEY_LEN..HEAD_KEY_LEN + 2]
                    .copy_from_slice(&(KEY_MAX as u16 + 1).to_le_bytes());
            }),
            // `total_len` follows the formula, so only the limit is broken.
            ("val_len past the limit", |h| {
                h[HEAD_VAL_LEN..HEAD_VAL_LEN + 4]
                    .copy_from_slice(&(VAL_MAX as u32 + 1).to_le_bytes());
                let total = encoded_len(5, VAL_MAX + 1, false);
                h[HEAD_TOTAL_LEN..HEAD_TOTAL_LEN + 4].copy_from_slice(&total.to_le_bytes());
            }),
            ("a key byte", |h| h[HEAD_MIN - 8 + 3] ^= 0x01),
        ];
        // The key of `key(1)` is "key-1", at offset 32 of the record.
        assert_eq!(after_damage(|_| {}), (Ok(()), Ok(())));
        for (what, damage) in damages {
            let (f, q) = after_damage(damage);
            starts_with(&f, "INV-7");
            starts_with(&q, "INV-7");
            assert!(f.is_err() && q.is_err(), "{what}");
        }
    }

    // A hot-copy flag changes the formula and the place of the key.
    #[test]
    fn the_quick_check_follows_the_hot_copy_flag() {
        let (f, q) = after_damage(|h| h[HEAD_FLAGS] |= FLAG_HOT_COPY);
        starts_with(&f, "INV-7");
        starts_with(&q, "INV-7");
    }

    // The group bit: a cache record with its durable bit set is another group.
    #[test]
    fn the_quick_check_reads_the_group_bit() {
        let (f, q) = after_damage(|h| h[HEAD_FLAGS] |= FLAG_DURABLE);
        starts_with(&f, "INV-7");
        starts_with(&q, "INV-7");
    }

    // The quick header constants are the ones `record::encode` writes.
    #[test]
    fn quick_head_agrees_with_encode() {
        let mut buf = vec![0u8; 512];
        for (class, lsn, tombstone, home, key, val) in [
            (Class::Cache, 0, false, None, &b"k"[..], &b""[..]),
            (
                Class::Cache,
                0,
                false,
                None,
                &b"a-longer-key"[..],
                &[7u8; 77][..],
            ),
            (Class::Durable, 9, false, None, &b"d"[..], &[1u8; 5][..]),
            (Class::Durable, 9, true, None, &b"tomb"[..], &b""[..]),
            (
                Class::Durable,
                9,
                false,
                Some(Addr::new(SegId(3), 64).expect("address")),
                &b"hot"[..],
                &[2u8; 33][..],
            ),
        ] {
            let spec = RecordSpec {
                lsn,
                epoch: 4,
                expire_at: 100,
                class,
                tombstone,
                home,
                key,
                value: val,
            };
            let total = encode(&spec, &mut buf);
            let fill = 64 + total;
            let mut image = vec![0u8; SEG_SIZE as usize];
            image[64..64 + total as usize].copy_from_slice(&buf[..total as usize]);
            assert_eq!(
                read_head(&image, 64, fill),
                Ok((class, key)),
                "{key:?} {class:?}"
            );
            // Not as far as fill: the record is not one of the segment.
            assert!(read_head(&image, 64, fill - 8).is_err());
        }
    }

    // The room around a record at the edges of the image.
    #[test]
    fn read_head_stays_inside_the_image() {
        let image = vec![0u8; 100];
        assert!(read_head(&image, 90, 100).is_err());
        assert!(read_head(&image, 4_000_000, 100).is_err());
        assert!(read_head(&[], 0, 0).is_err());
        // total_len 0 is no record.
        assert!(read_head(&image, 64, 100).is_err());
    }

    // INV-15.
    #[test]
    fn ram_segments_in_use_over_ram_segs_is_inv_15() {
        let mut rig = rig_with(5);
        let used = rig.shard.segs.ram_used();
        assert!(used >= 1);
        assert_eq!(both(&rig), (Ok(()), Ok(())));
        rig.shard.cfg.ram_segs = used;
        assert_eq!(both(&rig), (Ok(()), Ok(())), "at the limit");
        rig.shard.cfg.ram_segs = used - 1;
        let (f, q) = both(&rig);
        starts_with(&f, "INV-15");
        assert_eq!(f, q);
    }

    /// A rig whose new area holds sealed segments (large PUTs, no eviction yet).
    fn rig_with_queue() -> Rig {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let mut i = 0;
        while rig.shard.new_area.len() < 3 {
            assert_eq!(rig.put(&key(i), &value(i, 8_000), 0), Response::Ok);
            i += 1;
            assert!(i < 2_000);
        }
        assert_eq!(both(&rig), (Ok(()), Ok(())));
        rig
    }

    fn assert_inv_15(rig: &Rig, part: &str) {
        let (f, q) = both(rig);
        starts_with(&f, "INV-15");
        assert!(f.as_ref().unwrap_err().contains(part), "{f:?}");
        assert_eq!(f, q, "the quick check says the same");
    }

    // Planted bug: `alloc_ram` does not count the segment it hands out. The
    // counter and `ram_segs` agree, the table does not.
    #[test]
    fn a_counter_below_the_segments_in_use_is_inv_15() {
        let mut rig = rig_with_queue();
        rig.shard.segs.skew_ram_used_for_test(-1);
        assert_inv_15(&rig, "the counter says");
    }

    // Planted bug: `free_ram` does not count the segment it returns.
    #[test]
    fn a_counter_above_the_segments_in_use_is_inv_15() {
        let mut rig = rig_with_queue();
        let seg = rig.shard.new_area.pop_front().expect("queued");
        rig.shard.segs.free_ram(seg);
        rig.shard.segs.skew_ram_used_for_test(1);
        assert_inv_15(&rig, "the counter says");
    }

    // Planted bug: the segment eviction took off the queue goes back on it
    // after it was freed, so the queue holds the id of a free segment.
    #[test]
    fn a_freed_segment_left_in_a_queue_is_inv_15() {
        let mut rig = rig_with_queue();
        let seg = rig.shard.new_area.pop_front().expect("queued");
        rig.shard.segs.free_ram(seg);
        rig.shard.new_area.push_back(seg);
        assert_inv_15(&rig, "which is free");
        let mut rig = rig_with_queue();
        let seg = rig.shard.new_area.pop_front().expect("queued");
        rig.shard.segs.free_ram(seg);
        rig.shard.new_area.push_back(seg);
        rig.shard.hot_area.push_back(seg);
        assert!(full(&rig).is_err());
    }

    #[test]
    fn a_segment_in_use_that_is_nowhere_is_inv_15() {
        let mut rig = rig_with_queue();
        let seg = rig.shard.new_area.pop_front().expect("queued");
        assert!(rig.shard.segs.meta(seg).is_some());
        assert_inv_15(&rig, "is in use but is in no queue");
    }

    #[test]
    fn a_segment_in_two_places_is_inv_15() {
        let mut rig = rig_with_queue();
        let seg = rig.shard.new_area.ids()[0];
        rig.shard.new_area.push_back(seg);
        assert_inv_15(&rig, "is in two places");
        let mut rig = rig_with_queue();
        let open = rig.shard.open_new.expect("open");
        rig.shard.new_area.push_back(open);
        assert_inv_15(&rig, "is in two places");
    }

    #[test]
    fn a_queued_segment_of_the_wrong_state_or_stream_is_inv_15() {
        let mut rig = rig_with_queue();
        let seg = rig.shard.new_area.pop_front().expect("queued");
        rig.shard.hot_area.push_back(seg);
        assert_inv_15(&rig, "of stream");
    }

    // INV-15 comes first when everything is wrong, and ids are not mixed up:
    // `INV-1` is not a prefix match for `INV-15`.
    #[test]
    fn errors_start_with_the_exact_id() {
        let mut rig = rig_with(3);
        rig.shard.cfg.ram_segs = 0;
        let e = full(&rig).expect_err("over budget");
        assert!(e.starts_with("INV-15: "), "{e}");
    }

    // A long run with evictions, copies to the hot area and expiry: both
    // checks stay quiet at every step.
    #[test]
    fn both_checks_hold_through_evictions() {
        let mut rig = Rig::new(cfg(RAM_SEGS_MIN));
        let hot = b"hot".to_vec();
        assert_eq!(rig.put(&hot, b"stays", 0), Response::Ok);
        for i in 0..2_500u32 {
            let len = [8_000, 3_000, 200][(i % 3) as usize];
            let ttl = if i % 5 == 0 { 20 } else { 0 };
            assert_eq!(rig.put(&key(i % 700), &value(i, len), ttl), Response::Ok);
            if i % 7 == 0 {
                assert_eq!(rig.get(&hot), Response::Value(b"stays".to_vec()));
            }
            if i % 10 == 0 {
                assert_eq!(rig.del(&key((i * 3) % 700)), Response::Ok);
            }
            if i % 400 == 399 {
                rig.now = at(rig.now.wall_s + 30);
            }
            if i % 25 == 0 {
                let (f, q) = both(&rig);
                assert_eq!((f, q), (Ok(()), Ok(())), "after PUT {i}");
            }
        }
        // The shard answered through `Machine`, as the simulator does.
        let out = rig.step(Event::Request {
            conn: CONN,
            req_id: 9_999,
            op: Op::Stats,
        });
        assert!(matches!(
            out.first(),
            Some(crate::api::Action::Reply { .. })
        ));
        assert!(rig.shard.stats.ram_drop_cold > 0);
    }
}
