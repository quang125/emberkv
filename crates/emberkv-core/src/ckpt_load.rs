//! Reader of a checkpoint chain (`docs/formats.md` sections 7.1, 9 and 9.4;
//! `docs/architecture.md` sections 13.1 and 13.5): pure, no `Shard`, no I/O,
//! no `Action`. The caller reads one CKPT segment at a time and gives its
//! whole image to `CkptLoad::add`.
//!
//! The input is untrusted (a disk after a crash, or a bit flip): nothing here
//! panics on any content, every count and length is checked against what was
//! really read before it is used, no allocation is sized by a field of the
//! input (a collection grows only by what the images hold, and a page's
//! overflow slots only up to the count its own buckets declare), and a chain
//! that loops fails on `chain_seq`.
//!
//! `add` validates the whole segment first and applies it second, so an `Err`
//! changes nothing and the same segment can be given again after a re-read.
//! One exception that a real index never reaches: when `import_page` drops a
//! slot because the overflow area is at its limit (`OVF_BUCKETS_MAX`,
//! 2^32 - 1 buckets), a durable slot would be lost. The page has been applied
//! by then, so the loader is marked broken and every later `add` is `Err`.

// The recovery (T-6.3 B) is the caller of this file.
#![allow(dead_code)]

use crate::ckpt_format::{
    decode_entry, seg_entry_at, slot_words, CkptEntry, CkptState, SegEntry, SEG_ENTRY_LEN,
};
use crate::consts::{BUCKETS_PER_PAGE, OFF_BITS, SEG_HDR, SEG_ID_BITS, SEG_SIZE};
use crate::index::{Index, PAGE_WORDS};
use crate::record::decode_seg_header;
use crate::segtab::SegState;
use crate::superblock::Superblock;
use crate::types::{Addr, Lsn, SegId, Stream};

/// Words of one bucket of a page: 7 slots and the overflow count.
const BUCKET_WORDS: usize = 8;
/// Position of the overflow count in a bucket (word 7).
const COUNT_WORD: usize = 7;
/// Mask of the address bits of a slot word.
const ADDR_MASK: u64 = (1 << (SEG_ID_BITS + OFF_BITS)) - 1;
/// First reserved bit of a slot word (`formats.md` section 4).
const RESERVED_SHIFT: u32 = 61;

const _: () = assert!(PAGE_WORDS == BUCKETS_PER_PAGE * BUCKET_WORDS);
const _: () = assert!(RESERVED_SHIFT == SEG_ID_BITS + OFF_BITS + 16 + 1 + 2 + 2);

/// What the caller does after `add`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoadStep {
    /// Read this segment next.
    More(SegId),
    /// The end entry was read and every check passed.
    Done,
}

/// The part of the checkpoint that the recovery needs.
#[derive(Debug)]
pub(crate) struct Loaded {
    pub index: Index,
    pub table: Vec<SegEntry>,
    pub state: CkptState,
    /// The segments of the chain, in order.
    pub chain: Vec<SegId>,
    /// Largest `seg_seq` in the headers of the chain.
    pub max_seg_seq: u64,
}

/// Where the reader is in the order of the entries: pages (kinds 1 and 2),
/// table chunks (3), state (4), end (5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Pages,
    Table,
    State,
    Done,
}

/// A main page read, waiting for the overflow entries that may follow it.
#[derive(Debug, Clone)]
struct Pending {
    page: u32,
    words: Box<[u64; PAGE_WORDS]>,
    /// Sum of word 7 of its buckets: the overflow words that must follow.
    want: u64,
    ovf: Vec<u64>,
    /// Non-zero slot words of the page, main and overflow.
    slots: u64,
}

/// A complete page, ready for `import_page`.
#[derive(Debug)]
struct Import {
    page: u32,
    words: Box<[u64; PAGE_WORDS]>,
    ovf: Vec<u64>,
    slots: u64,
}

/// What a walk changes in the reader, kept apart until the segment is valid.
#[derive(Debug, Clone)]
struct Progress {
    phase: Phase,
    /// Number of kind 1 entries so far: the page expected next.
    next_page: u32,
    pending: Option<Pending>,
    /// Slot words (zeros included) of every kind 2 entry.
    ovf_total: u64,
    /// Non-zero slot words of every page read, the pending one included.
    slots: u64,
    /// Kind 3 entries so far: the chunk expected next.
    chunks: u32,
    /// Table entries so far.
    seg_entries: u64,
    /// `seg_id` of the last table entry.
    last_seg: Option<u32>,
    state: Option<CkptState>,
}

/// The result of a valid segment.
#[derive(Debug)]
struct Plan {
    prog: Progress,
    imports: Vec<Import>,
    entries: Vec<SegEntry>,
    /// `None` after the end entry.
    next: Option<SegId>,
    seg_seq: u64,
}

/// Reads one checkpoint, segment by segment.
#[derive(Debug)]
pub(crate) struct CkptLoad {
    ssd_segs: u32,
    /// Main table size, at least 1 (as `Index::new`).
    nbuckets: u32,
    store_id: u64,
    ckpt_lsn: Lsn,
    /// The segment to read next.
    cur: SegId,
    index: Index,
    prog: Progress,
    table: Vec<SegEntry>,
    chain: Vec<SegId>,
    max_seg_seq: u64,
    /// Set when a page could not be applied whole; see the module comment.
    broken: Option<String>,
}

/// The part of the store id that segment headers carry.
fn short_store_id(sb: &Superblock) -> u64 {
    let [a, b, c, d, e, f, g, h, ..] = sb.store_id;
    u64::from_le_bytes([a, b, c, d, e, f, g, h])
}

/// Is `w`, not 0, a slot that `import_page` keeps, pointing into the file?
fn check_slot(w: u64, ssd_segs: u32) -> Result<(), &'static str> {
    if w >> RESERVED_SHIFT != 0 {
        return Err("a slot has reserved bits set");
    }
    match Addr::from_raw(w & ADDR_MASK) {
        Some(a) if !a.is_none() => {
            if a.seg().0 < ssd_segs {
                Ok(())
            } else {
                Err("a slot points past the last segment")
            }
        }
        _ => Err("a slot has no valid address"),
    }
}

/// Move the pending page, if any, to `imports` once its overflow is whole.
fn flush(p: &mut Progress, imports: &mut Vec<Import>) -> Result<(), String> {
    let Some(pd) = p.pending.take() else {
        return Ok(());
    };
    if pd.ovf.len() as u64 != pd.want {
        return Err(format!(
            "page {} has {} overflow slots, its buckets count {}",
            pd.page,
            pd.ovf.len(),
            pd.want
        ));
    }
    imports.push(Import {
        page: pd.page,
        words: pd.words,
        ovf: pd.ovf,
        slots: pd.slots,
    });
    Ok(())
}

impl CkptLoad {
    /// None when `sb` has no checkpoint. `seg()` is then `ckpt_first_seg`,
    /// which the caller must find below `ssd_segs` before it reads it.
    pub(crate) fn new(sb: &Superblock) -> Option<CkptLoad> {
        let first = sb.ckpt_first_seg?;
        let nbuckets = sb.nbuckets.max(1);
        Some(CkptLoad {
            ssd_segs: sb.ssd_segs,
            nbuckets,
            store_id: short_store_id(sb),
            ckpt_lsn: sb.ckpt_lsn,
            cur: first,
            index: Index::new(nbuckets),
            prog: Progress {
                phase: Phase::Pages,
                next_page: 0,
                pending: None,
                ovf_total: 0,
                slots: 0,
                chunks: 0,
                seg_entries: 0,
                last_seg: None,
                state: None,
            },
            table: Vec::new(),
            chain: Vec::new(),
            max_seg_seq: 0,
            broken: None,
        })
    }

    /// The segment to read next.
    pub(crate) fn seg(&self) -> SegId {
        self.cur
    }

    /// Takes the whole image of `seg()`. On `Err`, which carries a reason,
    /// nothing has changed, and the same segment can be given again. Any
    /// content is valid input.
    pub(crate) fn add(&mut self, image: &[u8]) -> Result<LoadStep, String> {
        if let Some(why) = &self.broken {
            return Err(why.clone());
        }
        if self.prog.phase == Phase::Done {
            return Err("the checkpoint was already read to its end".to_string());
        }
        let plan = self.walk(image)?;

        self.prog = plan.prog;
        self.table.extend(plan.entries);
        self.chain.push(self.cur);
        self.max_seg_seq = self.max_seg_seq.max(plan.seg_seq);
        for im in plan.imports {
            let before = self.index.used_slots();
            self.index.import_page(im.page, &im.words, &im.ovf);
            let got = self.index.used_slots().saturating_sub(before);
            if got != im.slots {
                return Err(self.break_with(format!(
                    "page {}: {} slots imported of {} read (overflow area full)",
                    im.page, got, im.slots
                )));
            }
        }
        match plan.next {
            Some(next) => {
                self.cur = next;
                Ok(LoadStep::More(next))
            }
            None => {
                if self.index.used_slots() != self.prog.slots {
                    return Err(self.break_with(format!(
                        "index holds {} slots, the pages had {}",
                        self.index.used_slots(),
                        self.prog.slots
                    )));
                }
                Ok(LoadStep::Done)
            }
        }
    }

    /// After `Done`. Calling it before is a programmer error (panic).
    pub(crate) fn finish(self) -> Loaded {
        assert!(
            self.prog.phase == Phase::Done,
            "CkptLoad::finish before Done"
        );
        let Some(state) = self.prog.state else {
            panic!("CkptLoad::finish: Done without a state entry");
        };
        Loaded {
            index: self.index,
            table: self.table,
            state,
            chain: self.chain,
            max_seg_seq: self.max_seg_seq,
        }
    }

    fn break_with(&mut self, why: String) -> String {
        self.broken = Some(why.clone());
        why
    }

    /// Validate `image` as `seg()` against the progress so far. Changes
    /// nothing in `self`.
    fn walk(&self, image: &[u8]) -> Result<Plan, String> {
        let seg = self.cur;
        let at_seg = |m: &str| format!("segment {}: {m}", seg.0);
        if image.len() != SEG_SIZE as usize {
            return Err(at_seg(&format!("image has {} bytes", image.len())));
        }
        if self.chain.len() >= self.ssd_segs as usize {
            return Err(at_seg("the chain is longer than the file"));
        }
        let h = decode_seg_header(image).map_err(|e| at_seg(&format!("header: {e:?}")))?;
        if h.stream != Stream::Ckpt {
            return Err(at_seg("header names another stream"));
        }
        if h.seg_id != seg {
            return Err(at_seg(&format!("header names segment {}", h.seg_id.0)));
        }
        if h.store_id != self.store_id {
            return Err(at_seg("header has another store id"));
        }
        let want_seq = self.chain.len() as u64 + 1;
        if h.chain_seq != want_seq {
            return Err(at_seg(&format!(
                "chain_seq {} where {want_seq} is next",
                h.chain_seq
            )));
        }

        let mut p = self.prog.clone();
        let mut imports = Vec::new();
        let mut entries = Vec::new();
        let mut at = SEG_HDR;
        loop {
            let decoded = decode_entry(image, at)
                .map_err(|e| at_seg(&format!("offset {at}: entry: {e:?}")))?;
            let Some((entry, end)) = decoded else {
                break;
            };
            if p.phase == Phase::Done {
                return Err(at_seg(&format!("offset {at}: data after the end entry")));
            }
            self.step(&mut p, entry, &mut imports, &mut entries)
                .map_err(|m| at_seg(&format!("offset {at}: {m}")))?;
            at = end;
        }

        let next = if p.phase == Phase::Done {
            None
        } else {
            match h.next_seg {
                Some(n) if n.0 < self.ssd_segs => Some(n),
                Some(n) => {
                    return Err(at_seg(&format!(
                        "next_seg {} is past the last segment",
                        n.0
                    )));
                }
                None => return Err(at_seg("no end entry and no next segment")),
            }
        };
        Ok(Plan {
            prog: p,
            imports,
            entries,
            next,
            seg_seq: h.seg_seq,
        })
    }

    /// One entry, in the order of `formats.md` section 9.4.
    fn step(
        &self,
        p: &mut Progress,
        entry: CkptEntry<'_>,
        imports: &mut Vec<Import>,
        entries: &mut Vec<SegEntry>,
    ) -> Result<(), String> {
        let main_pages = self.index.main_pages();
        match entry {
            CkptEntry::MainPage { page, body } => {
                if p.phase != Phase::Pages {
                    return Err("a page after the table".to_string());
                }
                flush(p, imports)?;
                if page != p.next_page {
                    return Err(format!("page {page} where page {} is next", p.next_page));
                }
                if page >= main_pages {
                    return Err(format!("page {page} past the table of {main_pages} pages"));
                }
                let mut words = Box::new([0u64; PAGE_WORDS]);
                for (d, w) in words.iter_mut().zip(slot_words(body)) {
                    *d = w;
                }
                let mut want = 0u64;
                let mut slots = 0u64;
                for (i, b) in words.as_chunks::<BUCKET_WORDS>().0.iter().enumerate() {
                    let n = u64::from(page) * BUCKETS_PER_PAGE as u64 + i as u64;
                    if n >= u64::from(self.nbuckets) {
                        if b.iter().any(|&w| w != 0) {
                            return Err(format!("bucket {n} past the table is not zero"));
                        }
                        continue;
                    }
                    for &w in &b[..COUNT_WORD] {
                        if w != 0 {
                            check_slot(w, self.ssd_segs)
                                .map_err(|m| format!("{m} (page {page})"))?;
                            slots += 1;
                        }
                    }
                    want = want.saturating_add(b[COUNT_WORD]);
                }
                p.slots = p.slots.saturating_add(slots);
                p.next_page += 1;
                p.pending = Some(Pending {
                    page,
                    words,
                    want,
                    ovf: Vec::new(),
                    slots,
                });
            }
            CkptEntry::Overflow { page, body } => {
                if p.phase != Phase::Pages {
                    return Err("overflow slots after the table".to_string());
                }
                let Some(pd) = p.pending.as_mut() else {
                    return Err(format!("overflow slots of page {page} without the page"));
                };
                if pd.page != page {
                    return Err(format!(
                        "overflow slots of page {page} after page {}",
                        pd.page
                    ));
                }
                let n = (body.len() / 8) as u64;
                if (pd.ovf.len() as u64).saturating_add(n) > pd.want {
                    return Err(format!(
                        "more overflow slots of page {page} than its buckets count ({})",
                        pd.want
                    ));
                }
                let mut slots = 0u64;
                for w in slot_words(body) {
                    if w != 0 {
                        check_slot(w, self.ssd_segs).map_err(|m| format!("{m} (page {page})"))?;
                        slots += 1;
                    }
                    pd.ovf.push(w);
                }
                pd.slots += slots;
                p.slots = p.slots.saturating_add(slots);
                p.ovf_total = p.ovf_total.saturating_add(n);
            }
            CkptEntry::SegTable { chunk, body } => {
                match p.phase {
                    Phase::Pages => {
                        if p.next_page != main_pages {
                            return Err(format!(
                                "table after {} pages of {main_pages}",
                                p.next_page
                            ));
                        }
                        flush(p, imports)?;
                        p.phase = Phase::Table;
                    }
                    Phase::Table => {}
                    _ => return Err("a table chunk after the state".to_string()),
                }
                if chunk != p.chunks {
                    return Err(format!("chunk {chunk} where chunk {} is next", p.chunks));
                }
                for i in 0..body.len() / SEG_ENTRY_LEN {
                    let e = seg_entry_at(body, i).map_err(|e| format!("table entry {i}: {e:?}"))?;
                    if e.state == SegState::Free {
                        return Err(format!("table entry of segment {} is Free", e.seg.0));
                    }
                    if e.stream == Stream::Ckpt {
                        return Err(format!("table entry of segment {} is CKPT", e.seg.0));
                    }
                    if e.seg.0 >= self.ssd_segs {
                        return Err(format!("table entry of segment {} past the file", e.seg.0));
                    }
                    if e.fill > SEG_SIZE {
                        return Err(format!(
                            "table entry of segment {} has fill {}",
                            e.seg.0, e.fill
                        ));
                    }
                    if p.last_seg.is_some_and(|l| e.seg.0 <= l) {
                        return Err(format!(
                            "table entry of segment {} is out of order",
                            e.seg.0
                        ));
                    }
                    p.last_seg = Some(e.seg.0);
                    entries.push(e);
                }
                p.seg_entries += (body.len() / SEG_ENTRY_LEN) as u64;
                p.chunks = p.chunks.checked_add(1).ok_or("too many table chunks")?;
            }
            CkptEntry::State(s) => {
                match p.phase {
                    Phase::Pages => {
                        if p.next_page != main_pages {
                            return Err(format!(
                                "state after {} pages of {main_pages}",
                                p.next_page
                            ));
                        }
                        flush(p, imports)?;
                    }
                    Phase::Table => {}
                    _ => return Err("a second state entry".to_string()),
                }
                if s.replay_off > SEG_SIZE {
                    return Err(format!("replay_off {} is past the segment", s.replay_off));
                }
                p.state = Some(s);
                p.phase = Phase::State;
            }
            CkptEntry::End => {
                let (Phase::State, Some(s)) = (p.phase, p.state) else {
                    return Err("end entry before the state entry".to_string());
                };
                if s.n_main_pages != p.next_page || s.n_main_pages != main_pages {
                    return Err(format!(
                        "state counts {} pages, {} read, table has {main_pages}",
                        s.n_main_pages, p.next_page
                    ));
                }
                if u64::from(s.n_overflow_slots) != p.ovf_total {
                    return Err(format!(
                        "state counts {} overflow slots, {} read",
                        s.n_overflow_slots, p.ovf_total
                    ));
                }
                if u64::from(s.n_seg_entries) != p.seg_entries {
                    return Err(format!(
                        "state counts {} table entries, {} read",
                        s.n_seg_entries, p.seg_entries
                    ));
                }
                if s.ckpt_lsn != self.ckpt_lsn {
                    return Err(format!(
                        "state has ckpt_lsn {}, the superblock {}",
                        s.ckpt_lsn, self.ckpt_lsn
                    ));
                }
                if s.replay_seg.0 >= self.ssd_segs {
                    return Err(format!("replay_seg {} is past the file", s.replay_seg.0));
                }
                p.phase = Phase::Done;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
impl CkptLoad {
    /// Test hook: cap the overflow area of the index being built.
    pub(crate) fn limit_overflow_for_test(&mut self, n: u32) {
        self.index.limit_overflow_for_test(n);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use emberkv_hash::Crc32c;

    use super::*;
    use crate::ckpt_format::{
        encode_end, encode_main_page, encode_overflow, encode_seg_table, encode_state,
    };
    use crate::consts::REC_ALIGN;
    use crate::index::Probe;
    use crate::record::{encode_seg_header, SegHeader};
    use crate::types::Class;

    const SSD_SEGS: u32 = 4096;
    const STORE: u64 = 0x1122_3344_5566_7788;
    const CKPT_LSN: u64 = 500;
    /// Segments of the chains the tests build, in chain order.
    const IDS: [u32; 8] = [7, 3, 9, 4, 11, 5, 12, 6];
    /// `seg_seq` of the first segment of a chain; the others follow.
    const SEQ0: u64 = 100;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    // --- builders ------------------------------------------------------------------

    /// A distinct valid address.
    fn addr(n: u32) -> Addr {
        Addr::new(SegId(n / 1000 + 1), SEG_HDR + (n % 1000) * REC_ALIGN).expect("valid address")
    }

    /// The word of a slot with address number `n`, written by hand from
    /// `formats.md` section 4: address, tag at bit 40, class at bit 56.
    fn word(n: u32, tag: u16, durable: bool) -> u64 {
        addr(n).raw() | (u64::from(tag) << 40) | (u64::from(durable) << 56)
    }

    fn probe(nbuckets: u32, b: u32, tag: u16, class: Class) -> Probe {
        let hm = (u64::from(b) << 32).div_ceil(u64::from(nbuckets));
        Probe {
            hm: u32::try_from(hm).expect("hm fits u32"),
            tag,
            class,
        }
    }

    struct Fix {
        nbuckets: u32,
        ix: Index,
        probes: Vec<Probe>,
        table: Vec<SegEntry>,
        state: CkptState,
    }

    fn table_of(n: u32) -> Vec<SegEntry> {
        (0..n)
            .map(|i| SegEntry {
                seg: SegId(i + 1),
                state: if i % 4 == 0 {
                    SegState::Open
                } else {
                    SegState::Sealed
                },
                stream: [Stream::D0, Stream::C(1), Stream::D1][i as usize % 3],
                fill: 4096 * (i % 200 + 1),
                rec_total: 10 + i,
                rec_live: 5,
                max_expire: i,
                seg_seq: u64::from(i) + 1,
            })
            .collect()
    }

    /// An index with `count` slots in each `(bucket, count)` of `plan`.
    fn fixture(nbuckets: u32, plan: &[(u32, u32)], table: u32) -> Fix {
        let mut ix = Index::new(nbuckets);
        let mut probes = Vec::new();
        let mut n = 0u32;
        for &(b, count) in plan {
            for _ in 0..count {
                n += 1;
                let class = if n % 3 == 0 {
                    Class::Cache
                } else {
                    Class::Durable
                };
                let p = probe(nbuckets, b, n as u16, class);
                ix.insert(p, addr(n), 0, 0).expect("room");
                probes.push(p);
            }
        }
        let table = table_of(table);
        let state = state_of(&ix, &table);
        Fix {
            nbuckets,
            ix,
            probes,
            table,
            state,
        }
    }

    fn default_fix() -> Fix {
        fixture(192, &[(5, 3), (67, 12), (130, 9), (191, 20)], 5)
    }

    fn state_of(ix: &Index, table: &[SegEntry]) -> CkptState {
        CkptState {
            ckpt_lsn: CKPT_LSN,
            next_lsn: CKPT_LSN + 40,
            next_seg_seq: 90,
            replay_seg: SegId(1),
            replay_off: 64,
            replay_chain_seq: 1,
            wall_floor: 1_700_000_000,
            n_main_pages: ix.main_pages(),
            n_overflow_slots: u32::try_from(ix.overflow_slots()).expect("small"),
            n_seg_entries: u32::try_from(table.len()).expect("small"),
            has_cache: false,
            epoch: 2,
        }
    }

    fn sb_for(f: &Fix) -> Superblock {
        let mut store_id = [0u8; 16];
        store_id[..8].copy_from_slice(&STORE.to_le_bytes());
        store_id[8] = 0xEE;
        Superblock {
            shard_id: 0,
            nshards: 1,
            store_id,
            hash_seed: 1,
            ssd_segs: SSD_SEGS,
            nbuckets: f.nbuckets,
            sb_seq: 3,
            clean: false,
            ckpt_first_seg: Some(SegId(IDS[0])),
            d0_first_seg: SegId(0),
            ckpt_lsn: CKPT_LSN,
            wall_floor: 1_700_000_000,
            epoch: 2,
        }
    }

    /// The entries of a checkpoint, with `tweak` applied to each page before it
    /// is encoded.
    fn entries_with(
        f: &Fix,
        table: &[SegEntry],
        state: &CkptState,
        mut tweak: impl FnMut(u32, &mut [u64; PAGE_WORDS], &mut Vec<u64>),
    ) -> Vec<Vec<u8>> {
        let mut q = VecDeque::new();
        for page in 0..f.ix.main_pages() {
            let mut words = [0u64; PAGE_WORDS];
            let mut ovf = Vec::new();
            f.ix.export_page(page, &mut words, &mut ovf);
            tweak(page, &mut words, &mut ovf);
            encode_main_page(page, &words, &mut q);
            encode_overflow(page, &ovf, &mut q);
        }
        encode_seg_table(table, &mut q);
        encode_state(state, &mut q);
        encode_end(&mut q);
        q.into_iter().collect()
    }

    fn entries(f: &Fix) -> Vec<Vec<u8>> {
        entries_with(f, &f.table, &f.state, |_, _, _| {})
    }

    fn kinds(e: &[Vec<u8>]) -> Vec<u8> {
        e.iter().map(|x| x[0]).collect()
    }

    /// The same entry with another `id` and the right CRC.
    fn with_id(e: &[u8], id: u32) -> Vec<u8> {
        let mut v = e.to_vec();
        v[8..12].copy_from_slice(&id.to_le_bytes());
        let mut c = Crc32c::new();
        c.update(&v[..12]);
        c.update(&v[16..]);
        v[12..16].copy_from_slice(&c.finish().to_le_bytes());
        v
    }

    fn header(seg: u32, chain_seq: u64, next: Option<u32>) -> SegHeader {
        SegHeader {
            stream: Stream::Ckpt,
            seg_id: SegId(seg),
            created_s: 1,
            seg_seq: SEQ0 + chain_seq - 1,
            first_lsn: 0,
            next_seg: next.map(SegId),
            epoch: 1,
            store_id: STORE,
            chain_seq,
        }
    }

    struct Built {
        imgs: Vec<Vec<u8>>,
        ids: Vec<SegId>,
        fills: Vec<u32>,
    }

    /// Entries into segments, as the writer does it: in order, one segment
    /// when they fit, a new one before entry `i` for each `i` of `breaks` and
    /// when an entry does not fit.
    fn pack(entries: &[Vec<u8>], breaks: &[usize]) -> Built {
        let mut groups: Vec<Vec<&Vec<u8>>> = vec![Vec::new()];
        let mut fill = SEG_HDR as usize;
        for (i, e) in entries.iter().enumerate() {
            let none_yet = groups.last().is_some_and(|g| g.is_empty());
            if (breaks.contains(&i) || fill + e.len() > SEG_SIZE as usize) && !none_yet {
                groups.push(Vec::new());
                fill = SEG_HDR as usize;
            }
            if let Some(g) = groups.last_mut() {
                g.push(e);
            }
            fill += e.len();
        }
        assert!(groups.len() <= IDS.len());
        let mut b = Built {
            imgs: Vec::new(),
            ids: Vec::new(),
            fills: Vec::new(),
        };
        for (i, g) in groups.iter().enumerate() {
            let next = (i + 1 < groups.len()).then(|| IDS[i + 1]);
            let mut img = vec![0u8; SEG_SIZE as usize];
            encode_seg_header(&header(IDS[i], i as u64 + 1, next), &mut img);
            let mut at = SEG_HDR as usize;
            for e in g {
                img[at..at + e.len()].copy_from_slice(e);
                at += e.len();
            }
            b.imgs.push(img);
            b.ids.push(SegId(IDS[i]));
            b.fills.push(at as u32);
        }
        b
    }

    fn rewrite_header(img: &mut [u8], f: impl FnOnce(&mut SegHeader)) {
        let mut h = decode_seg_header(img).expect("valid header");
        f(&mut h);
        encode_seg_header(&h, img);
    }

    /// Feed a whole chain; the reader must ask for the segments in order.
    fn load_all(sb: &Superblock, b: &Built) -> Loaded {
        let mut ld = CkptLoad::new(sb).expect("checkpoint");
        for (i, img) in b.imgs.iter().enumerate() {
            assert_eq!(ld.seg(), b.ids[i]);
            let step = ld.add(img).expect("valid segment");
            if i + 1 < b.imgs.len() {
                assert_eq!(step, LoadStep::More(b.ids[i + 1]));
            } else {
                assert_eq!(step, LoadStep::Done);
            }
        }
        ld.finish()
    }

    fn pages_of(ix: &Index) -> Vec<(Vec<u64>, Vec<u64>)> {
        (0..ix.main_pages())
            .map(|p| {
                let mut w = [0u64; PAGE_WORDS];
                let mut o = Vec::new();
                ix.export_page(p, &mut w, &mut o);
                (w.to_vec(), o)
            })
            .collect()
    }

    fn slots_of(ix: &Index) -> Vec<(u32, crate::types::Slot)> {
        let mut v = Vec::new();
        ix.for_each_slot(|b, s| v.push((b, s)));
        v
    }

    fn same(a: &Loaded, b: &Loaded) {
        assert_eq!(a.index.used_slots(), b.index.used_slots());
        assert_eq!(a.index.overflow_slots(), b.index.overflow_slots());
        assert_eq!(a.index.overflow_buckets(), b.index.overflow_buckets());
        assert_eq!(pages_of(&a.index), pages_of(&b.index));
        assert_eq!(slots_of(&a.index), slots_of(&b.index));
        assert_eq!(a.table, b.table);
        assert_eq!(a.state, b.state);
        assert_eq!(a.chain, b.chain);
        assert_eq!(a.max_seg_seq, b.max_seg_seq);
    }

    /// The reader refuses `bad` as chain segment `k` (after the good ones
    /// before it), changes nothing, and then takes the good chain to the same
    /// result as a reader that never saw `bad`. Returns the reason.
    fn refused(sb: &Superblock, good: &Built, k: usize, bad: &[u8]) -> String {
        let mut ld = CkptLoad::new(sb).expect("checkpoint");
        for img in &good.imgs[..k] {
            assert!(matches!(ld.add(img), Ok(LoadStep::More(_))));
        }
        let seg = ld.seg();
        let err = ld.add(bad).expect_err("bad image refused");
        assert_eq!(ld.seg(), seg, "the segment to read does not move");
        let mut last = None;
        for (i, img) in good.imgs.iter().enumerate().skip(k) {
            assert_eq!(ld.seg(), good.ids[i]);
            last = Some(ld.add(img).expect("the good image is taken"));
        }
        assert_eq!(last, Some(LoadStep::Done));
        same(&ld.finish(), &load_all(sb, good));
        err
    }

    /// `bad_entries` in one segment, refused where the good chain is `good`.
    fn refused_entries(f: &Fix, bad_entries: &[Vec<u8>]) -> String {
        let good = pack(&entries(f), &[]);
        let bad = pack(bad_entries, &[]);
        assert_eq!(bad.imgs.len(), 1);
        refused(&sb_for(f), &good, 0, &bad.imgs[0])
    }

    // --- acceptance 12: the index comes back exactly --------------------------------

    fn check_index_roundtrip(f: &Fix, breaks: &[usize]) -> Built {
        let b = pack(&entries(f), breaks);
        let got = load_all(&sb_for(f), &b);
        assert_eq!(got.index.used_slots(), f.ix.used_slots());
        assert_eq!(got.index.overflow_slots(), f.ix.overflow_slots());
        assert_eq!(got.index.overflow_buckets(), f.ix.overflow_buckets());
        assert_eq!(
            pages_of(&got.index),
            pages_of(&f.ix),
            "every page, word 7 included"
        );
        assert_eq!(slots_of(&got.index), slots_of(&f.ix));
        for p in f
            .probes
            .iter()
            .step_by(if f.probes.len() > 1000 { 97 } else { 1 })
        {
            let want: Vec<_> = f.ix.candidates(*p).iter().collect();
            let have: Vec<_> = got.index.candidates(*p).iter().collect();
            assert!(!want.is_empty());
            assert_eq!(have, want);
        }
        assert_eq!(got.table, f.table);
        assert_eq!(got.state, f.state);
        assert_eq!(got.chain, b.ids);
        assert_eq!(got.max_seg_seq, SEQ0 + b.ids.len() as u64 - 1);
        b
    }

    const DEFAULT_KINDS: [u8; 8] = [1, 1, 2, 1, 2, 3, 4, 5];

    #[test]
    fn a_chain_of_one_segment_loads_every_slot() {
        let f = default_fix();
        assert_eq!(kinds(&entries(&f)), DEFAULT_KINDS);
        let b = check_index_roundtrip(&f, &[]);
        assert_eq!(b.imgs.len(), 1);
    }

    #[test]
    fn a_table_that_is_not_a_multiple_of_a_page_loads() {
        // Page 1 has only 36 of its 64 buckets; the rest are zero words.
        let f = fixture(100, &[(0, 8), (63, 2), (99, 15)], 3);
        assert_eq!(f.ix.main_pages(), 2);
        check_index_roundtrip(&f, &[]);
    }

    #[test]
    fn a_chain_of_several_segments_loads_like_one() {
        let f = default_fix();
        let one = load_all(&sb_for(&f), &pack(&entries(&f), &[]));
        // Breaks between the entries, also between a page and its overflow
        // entries (index 2 follows the page of entry 1).
        for breaks in [
            vec![1],
            vec![2],
            vec![2, 4],
            vec![1, 2, 3, 4, 5],
            vec![5, 6, 7],
            vec![1, 2, 3, 4, 5, 6, 7],
        ] {
            let b = check_index_roundtrip(&f, &breaks);
            assert_eq!(b.imgs.len(), breaks.len() + 1, "{breaks:?}");
            let got = load_all(&sb_for(&f), &b);
            assert_eq!(got.chain, b.ids);
            assert_eq!(got.max_seg_seq, SEQ0 + breaks.len() as u64);
            assert_eq!(pages_of(&got.index), pages_of(&one.index));
            assert_eq!(got.table, one.table);
            assert_eq!(got.state, one.state);
        }
    }

    #[test]
    fn overflow_entries_of_one_page_span_two_segments() {
        // 8300 slots in one bucket: 8293 overflow slots, two kind 2 entries.
        let f = fixture(64, &[(9, 8300)], 2);
        let e = entries(&f);
        assert_eq!(kinds(&e), [1, 2, 2, 3, 4, 5]);
        // The second kind 2 entry starts the second segment.
        let b = check_index_roundtrip(&f, &[2]);
        assert_eq!(b.imgs.len(), 2);
        // The page alone in the first segment; every entry alone.
        check_index_roundtrip(&f, &[1]);
        check_index_roundtrip(&f, &[1, 2, 3]);
    }

    #[test]
    fn a_table_of_two_chunks_loads() {
        let f = fixture(64, &[(1, 4)], 1030);
        let e = entries(&f);
        assert_eq!(kinds(&e), [1, 3, 3, 4, 5]);
        check_index_roundtrip(&f, &[]);
        check_index_roundtrip(&f, &[2]);
    }

    #[test]
    fn an_empty_index_and_an_empty_table_load() {
        let f = fixture(64, &[], 0);
        let e = entries(&f);
        assert_eq!(kinds(&e), [1, 4, 5]);
        let got = load_all(&sb_for(&f), &pack(&e, &[]));
        assert_eq!(got.index.used_slots(), 0);
        assert!(got.table.is_empty());
    }

    /// A zero slot in an overflow run is skipped; word 7 of the main bucket is
    /// reset to 0 and then counts what was really loaded.
    #[test]
    fn a_zero_in_the_overflow_run_is_skipped() {
        let f = fixture(64, &[], 1);
        let mut state = f.state;
        state.n_overflow_slots = 3;
        let (a, b, c) = (word(1, 11, true), word(2, 12, false), word(3, 13, true));
        let e = entries_with(&f, &f.table, &state, |page, words, ovf| {
            if page == 0 {
                words[0] = a;
                words[7] = 3;
                *ovf = vec![b, 0, c];
            }
        });
        let got = load_all(&sb_for(&f), &pack(&e, &[]));
        assert_eq!(got.index.used_slots(), 3);
        assert_eq!(got.index.overflow_slots(), 2);
        assert_eq!(got.index.overflow_buckets(), 1);
        let pages = pages_of(&got.index);
        assert_eq!(pages[0].0[0], a);
        assert_eq!(pages[0].0[7], 2, "the count of what was loaded");
        assert_eq!(pages[0].1, [b, c]);
    }

    #[test]
    fn the_loaded_overflow_area_has_no_half_finished_bucket_on_offer() {
        // 7 + 7 + 1 slots: the chain has two overflow buckets, the second
        // with one slot; a later insert into another chain takes a new bucket.
        let f = fixture(64, &[(2, 15)], 1);
        let mut got = load_all(&sb_for(&f), &pack(&entries(&f), &[]));
        assert_eq!(got.index.overflow_buckets(), 2);
        let p = probe(64, 40, 999, Class::Durable);
        for n in 0..8 {
            got.index.insert(p, addr(5000 + n), 0, 0).expect("room");
        }
        assert_eq!(got.index.overflow_buckets(), 3);
    }

    // --- the order of the entries --------------------------------------------------------

    #[test]
    fn entries_out_of_order_are_refused() {
        let f = default_fix();
        let e = entries(&f);
        assert_eq!(kinds(&e), DEFAULT_KINDS);
        let swap = |i: usize, j: usize| {
            let mut v = e.clone();
            v.swap(i, j);
            v
        };
        // Page 1 before page 0.
        let m = refused_entries(&f, &swap(0, 1));
        assert!(m.contains("page 1 where page 0"), "{m}");
        // The overflow of page 1 before its page.
        refused_entries(&f, &swap(1, 2));
        // The table before the last page.
        let mut v = e.clone();
        let t = v.remove(5);
        v.insert(3, t);
        refused_entries(&f, &v);
        // The state before the table, the end before the state.
        let m = refused_entries(&f, &swap(5, 6));
        assert!(m.contains("after the state"), "{m}");
        let m = refused_entries(&f, &swap(6, 7));
        assert!(m.contains("end entry before the state"), "{m}");
        // The table after the end.
        let mut v = e.clone();
        let t = v.remove(5);
        v.push(t);
        refused_entries(&f, &v);
        // A page after the table.
        let mut v = e.clone();
        v.insert(6, e[0].clone());
        let m = refused_entries(&f, &v);
        assert!(m.contains("a page after the table"), "{m}");
    }

    #[test]
    fn a_missing_or_a_double_page_is_refused() {
        let f = default_fix();
        let e = entries(&f);
        // Page 1 and its overflow gone.
        let mut v = e.clone();
        v.drain(1..3);
        let m = refused_entries(&f, &v);
        assert!(m.contains("page 2 where page 1"), "{m}");
        // The last page gone: the table comes early.
        let mut v = e.clone();
        v.drain(3..5);
        let m = refused_entries(&f, &v);
        assert!(m.contains("table after 2 pages of 3"), "{m}");
        // The first page gone.
        let mut v = e.clone();
        v.remove(0);
        refused_entries(&f, &v);
        // A page twice, also with its overflow.
        let mut v = e.clone();
        v.insert(1, e[0].clone());
        refused_entries(&f, &v);
        let mut v = e.clone();
        v.insert(3, e[1].clone());
        v.insert(4, e[2].clone());
        refused_entries(&f, &v);
        // One page too many: id 3 of a table with 3 pages.
        let mut v = e.clone();
        v.insert(5, with_id(&e[3], 3));
        let m = refused_entries(&f, &v);
        assert!(m.contains("page 3 past the table"), "{m}");
        // The overflow entry twice, or for another page.
        let mut v = e.clone();
        v.insert(3, e[2].clone());
        let m = refused_entries(&f, &v);
        assert!(m.contains("more overflow slots"), "{m}");
        let mut v = e.clone();
        v[2] = with_id(&e[2], 0);
        refused_entries(&f, &v);
        // An overflow entry for page 1 after page 0, which has none.
        let mut v = e.clone();
        v.insert(1, e[2].clone());
        refused_entries(&f, &v);
    }

    #[test]
    fn repeated_or_missing_table_state_and_end_entries_are_refused() {
        let f = default_fix();
        let e = entries(&f);
        // A table chunk twice, a gap in the chunk numbers.
        let mut v = e.clone();
        v.insert(6, e[5].clone());
        let m = refused_entries(&f, &v);
        assert!(m.contains("chunk 0 where chunk 1"), "{m}");
        let mut v = e.clone();
        v[5] = with_id(&e[5], 1);
        let m = refused_entries(&f, &v);
        assert!(m.contains("chunk 1 where chunk 0"), "{m}");
        // A second state, a second end, data after the end.
        let mut v = e.clone();
        v.insert(7, e[6].clone());
        let m = refused_entries(&f, &v);
        assert!(m.contains("second state"), "{m}");
        let mut v = e.clone();
        v.push(e[7].clone());
        let m = refused_entries(&f, &v);
        assert!(m.contains("after the end entry"), "{m}");
        let mut v = e.clone();
        v.push(e[3].clone());
        let m = refused_entries(&f, &v);
        assert!(m.contains("after the end entry"), "{m}");
        // No state; no table while the state counts entries.
        let mut v = e.clone();
        v.remove(6);
        let m = refused_entries(&f, &v);
        assert!(m.contains("end entry before the state"), "{m}");
        let mut v = e.clone();
        v.remove(5);
        let m = refused_entries(&f, &v);
        assert!(m.contains("state counts 5 table entries, 0 read"), "{m}");
    }

    #[test]
    fn a_missing_end_entry_is_refused() {
        let f = default_fix();
        let mut e = entries(&f);
        e.pop();
        let m = refused_entries(&f, &e);
        assert!(m.contains("no end entry and no next segment"), "{m}");

        // The same in the second segment of a chain.
        let good = pack(&entries(&f), &[6]);
        let bad = pack(&e, &[6]);
        assert_eq!(bad.imgs.len(), 2);
        refused(&sb_for(&f), &good, 1, &bad.imgs[1]);

        // A segment without the end entry that names a segment past the
        // file, or none.
        let mut img = bad.imgs[1].clone();
        rewrite_header(&mut img, |h| h.next_seg = Some(SegId(SSD_SEGS)));
        let m = refused(&sb_for(&f), &good, 1, &img);
        assert!(m.contains("past the last segment"), "{m}");
        let mut img = bad.imgs[0].clone();
        rewrite_header(&mut img, |h| h.next_seg = Some(SegId(SSD_SEGS + 5)));
        refused(&sb_for(&f), &good, 0, &img);
        let mut img = bad.imgs[0].clone();
        rewrite_header(&mut img, |h| h.next_seg = None);
        refused(&sb_for(&f), &good, 0, &img);
        // A first segment that stops at once and names no way on.
        let mut img = vec![0u8; SEG_SIZE as usize];
        encode_seg_header(&header(IDS[0], 1, None), &mut img);
        refused(&sb_for(&f), &good, 0, &img);
    }

    // --- the counts and the state ------------------------------------------------------------

    #[test]
    fn counts_that_differ_from_the_state_entry_are_refused() {
        let f = default_fix();
        type Edit = fn(&mut CkptState);
        let edits: [(&str, Edit); 10] = [
            ("pages", |s| s.n_main_pages += 1),
            ("pages", |s| s.n_main_pages -= 1),
            ("overflow slots", |s| s.n_overflow_slots += 1),
            ("overflow slots", |s| s.n_overflow_slots -= 1),
            ("table entries", |s| s.n_seg_entries += 1),
            ("table entries", |s| s.n_seg_entries -= 1),
            ("ckpt_lsn", |s| s.ckpt_lsn += 1),
            ("replay_seg", |s| s.replay_seg = SegId(SSD_SEGS)),
            ("replay_seg", |s| s.replay_seg = SegId(u32::MAX)),
            ("replay_off", |s| s.replay_off = SEG_SIZE + 8),
        ];
        for (what, edit) in edits {
            let mut state = f.state;
            edit(&mut state);
            let e = entries_with(&f, &f.table, &state, |_, _, _| {});
            let m = refused_entries(&f, &e);
            assert!(m.contains(what), "{what}: {m}");
        }
        // A state that the codec refuses.
        let mut state = f.state;
        state.replay_off = 60;
        refused_entries(&f, &entries_with(&f, &f.table, &state, |_, _, _| {}));
        // The superblock's checkpoint LSN is what counts.
        let good = pack(&entries(&f), &[]);
        let mut sb = sb_for(&f);
        sb.ckpt_lsn += 1;
        let mut ld = CkptLoad::new(&sb).expect("checkpoint");
        assert!(ld.add(&good.imgs[0]).is_err());
    }

    #[test]
    fn more_pages_than_the_table_has_are_refused() {
        // The table has 64 buckets, one page; the state says 2 pages and the
        // file has 2.
        let f = fixture(64, &[(3, 5)], 2);
        let mut state = f.state;
        state.n_main_pages = 2;
        let mut q = VecDeque::new();
        for page in 0..2u32 {
            let mut words = [0u64; PAGE_WORDS];
            let mut ovf = Vec::new();
            f.ix.export_page(page, &mut words, &mut ovf);
            encode_main_page(page, &words, &mut q);
        }
        encode_seg_table(&f.table, &mut q);
        encode_state(&state, &mut q);
        encode_end(&mut q);
        let e: Vec<_> = q.into_iter().collect();
        let m = refused_entries(&f, &e);
        assert!(m.contains("page 1 past the table of 1 pages"), "{m}");
    }

    // --- the headers ---------------------------------------------------------------------------

    #[test]
    fn a_wrong_header_is_refused() {
        let f = default_fix();
        let good = pack(&entries(&f), &[5]);
        assert_eq!(good.imgs.len(), 2);
        let sb = sb_for(&f);
        type Edit = fn(&mut SegHeader);
        let edits: [(&str, usize, Edit); 10] = [
            ("another stream", 0, |h| h.stream = Stream::D0),
            ("another stream", 0, |h| h.stream = Stream::RamNew),
            ("names segment 8", 0, |h| h.seg_id = SegId(8)),
            ("another store id", 0, |h| h.store_id ^= 1),
            ("chain_seq 2 where 1", 0, |h| h.chain_seq = 2),
            ("chain_seq 0 where 1", 0, |h| h.chain_seq = 0),
            ("chain_seq 1 where 2", 1, |h| h.chain_seq = 1),
            ("chain_seq 3 where 2", 1, |h| h.chain_seq = 3),
            ("names segment 7", 1, |h| h.seg_id = SegId(IDS[0])),
            ("another store id", 1, |h| h.store_id = 0),
        ];
        for (what, k, edit) in edits {
            let mut img = good.imgs[k].clone();
            rewrite_header(&mut img, edit);
            let m = refused(&sb, &good, k, &img);
            assert!(m.contains(what), "{what}: {m}");
        }
        // A header that is not a header.
        for (k, at) in [(0, 0), (0, 4), (0, 7), (0, 56), (0, 62), (1, 1), (1, 60)] {
            let mut img = good.imgs[k].clone();
            img[at] ^= 0x10;
            let m = refused(&sb, &good, k, &img);
            assert!(m.contains("header"), "{m}");
        }
        let img = vec![0u8; SEG_SIZE as usize];
        refused(&sb, &good, 0, &img);
    }

    #[test]
    fn a_chain_that_loops_fails_on_chain_seq() {
        let f = default_fix();
        let sb = sb_for(&f);
        // Segment 1 names itself.
        let good = pack(&entries(&f), &[6]);
        let mut a = good.imgs[0].clone();
        rewrite_header(&mut a, |h| h.next_seg = Some(h.seg_id));
        let mut ld = CkptLoad::new(&sb).expect("checkpoint");
        assert_eq!(ld.add(&a), Ok(LoadStep::More(SegId(IDS[0]))));
        let err = ld.add(&a).expect_err("loop");
        assert!(err.contains("chain_seq 1 where 2"), "{err}");
        assert_eq!(ld.seg(), SegId(IDS[0]));

        // Segment 2 names segment 1; neither has the end entry.
        let mut cut = entries(&f);
        cut.truncate(6);
        let two = pack(&cut, &[3]);
        assert_eq!(two.imgs.len(), 2);
        let a = two.imgs[0].clone();
        let mut b = two.imgs[1].clone();
        rewrite_header(&mut b, |h| h.next_seg = Some(SegId(IDS[0])));
        let mut ld = CkptLoad::new(&sb).expect("checkpoint");
        assert_eq!(ld.add(&a), Ok(LoadStep::More(SegId(IDS[1]))));
        assert_eq!(ld.add(&b), Ok(LoadStep::More(SegId(IDS[0]))));
        let err = ld.add(&a).expect_err("loop");
        assert!(err.contains("chain_seq 1 where 3"), "{err}");
        assert_eq!(ld.seg(), SegId(IDS[0]));
    }

    #[test]
    fn the_wrong_size_of_an_image_is_refused() {
        let f = default_fix();
        let good = pack(&entries(&f), &[]);
        let sb = sb_for(&f);
        for len in [0usize, 1, 63, 64, 4096, SEG_SIZE as usize - 1] {
            refused(&sb, &good, 0, &good.imgs[0][..len]);
        }
        let mut long = good.imgs[0].clone();
        long.push(0);
        refused(&sb, &good, 0, &long);
    }

    // --- the slots -------------------------------------------------------------------------------

    #[test]
    fn a_slot_that_cannot_be_kept_is_refused() {
        let f = default_fix();
        let bad_words = [
            // Past the last segment of the file.
            Addr::new(SegId(SSD_SEGS), SEG_HDR).expect("valid").raw() | (1 << 56),
            Addr::new(SegId((1 << 23) - 1), SEG_HDR)
                .expect("valid")
                .raw(),
            // A RAM-only segment.
            Addr::new(SegId(crate::consts::RAM_SEG_BASE), SEG_HDR)
                .expect("valid")
                .raw(),
            // Offset below the header.
            (3 << 17) | 1,
            // Reserved bits.
            word(1, 1, true) | (1 << 61),
            word(1, 1, true) | (1 << 63),
            // Only a tag, no address.
            1 << 40,
        ];
        for w in bad_words {
            // In a main bucket (page 0, bucket 5 has three slots), in an
            // overflow run (page 1), in a free place of a main bucket.
            for place in 0..3 {
                let e = entries_with(&f, &f.table, &f.state, |page, words, ovf| {
                    match (place, page) {
                        (0, 0) => words[5 * 8 + 1] = w,
                        (1, 1) => ovf[2] = w,
                        (2, 0) => words[63 * 8 + 6] = w,
                        _ => {}
                    }
                });
                let m = refused_entries(&f, &e);
                assert!(m.contains("slot"), "{w:#x}: {m}");
            }
        }
    }

    #[test]
    fn a_count_in_word_7_that_the_overflow_does_not_match_is_refused() {
        let f = default_fix();
        // Page 1: bucket 3 has 12 slots, 5 of them in overflow.
        for count in [0u64, 4, 6, 100, u64::MAX] {
            let e = entries_with(&f, &f.table, &f.state, |page, words, _| {
                if page == 1 {
                    words[3 * 8 + 7] = count;
                }
            });
            refused_entries(&f, &e);
        }
        // A count in a bucket with no overflow.
        let e = entries_with(&f, &f.table, &f.state, |page, words, _| {
            if page == 0 {
                words[8 + 7] = 1;
            }
        });
        refused_entries(&f, &e);
    }

    #[test]
    fn buckets_past_the_table_must_be_zero() {
        let f = fixture(100, &[(0, 2)], 1);
        for at in [36 * 8, 36 * 8 + 3, 36 * 8 + 7, 63 * 8 + 7] {
            let e = entries_with(&f, &f.table, &f.state, |page, words, _| {
                if page == 1 {
                    words[at] = if at % 8 == 7 { 1 } else { word(9, 9, true) };
                }
            });
            let m = refused_entries(&f, &e);
            assert!(m.contains("past the table"), "{m}");
        }
    }

    #[test]
    fn a_dropped_slot_is_never_accepted() {
        // The overflow area is at its limit: `import_page` drops the slot in
        // the overflow bucket. That is lost data, so the load fails, and the
        // loader stays failed because the page was already applied.
        let f = fixture(64, &[(4, 8)], 1);
        let good = pack(&entries(&f), &[]);
        let mut ld = CkptLoad::new(&sb_for(&f)).expect("checkpoint");
        ld.limit_overflow_for_test(0);
        let err = ld.add(&good.imgs[0]).expect_err("slot dropped");
        assert!(err.contains("overflow area full"), "{err}");
        assert!(ld.add(&good.imgs[0]).is_err());
        // With room for one overflow bucket the same chain loads.
        let mut ld = CkptLoad::new(&sb_for(&f)).expect("checkpoint");
        ld.limit_overflow_for_test(1);
        assert_eq!(ld.add(&good.imgs[0]), Ok(LoadStep::Done));
    }

    // --- the segment table -----------------------------------------------------------------------------

    #[test]
    fn a_table_that_breaks_the_rules_is_refused() {
        let f = fixture(64, &[(1, 3)], 6);
        type Edit = fn(&mut Vec<SegEntry>);
        let edits: [(&str, Edit); 9] = [
            ("is Free", |t| t[2].state = SegState::Free),
            ("is CKPT", |t| t[2].stream = Stream::Ckpt),
            ("past the file", |t| t[5].seg = SegId(SSD_SEGS)),
            // The codec refuses a RAM-only id and the RAM streams.
            ("table entry 5", |t| t[5].seg = SegId(u32::MAX)),
            ("out of order", |t| t[3].seg = t[2].seg),
            ("out of order", |t| t[3].seg = SegId(1)),
            ("has fill", |t| t[1].fill = SEG_SIZE + 1),
            ("table entry 1", |t| t[1].stream = Stream::RamNew),
            ("table entry 1", |t| t[1].stream = Stream::RamHot),
        ];
        for (what, edit) in edits {
            let mut t = f.table.clone();
            edit(&mut t);
            let e = entries_with(&f, &t, &f.state, |_, _, _| {});
            let m = refused_entries(&f, &e);
            assert!(m.contains(what), "{what}: {m}");
        }
        // Order across two chunks.
        let f = fixture(64, &[(1, 3)], 1030);
        let mut t = f.table.clone();
        t[1024].seg = SegId(5);
        let e = entries_with(&f, &t, &f.state, |_, _, _| {});
        let m = refused_entries(&f, &e);
        assert!(m.contains("out of order"), "{m}");
        // Segment 0 and the last segment of the file are fine.
        let mut t = table_of(3);
        t[0].seg = SegId(0);
        t[2].seg = SegId(SSD_SEGS - 1);
        let mut f = fixture(64, &[(1, 3)], 0);
        f.state.n_seg_entries = 3;
        f.table = t;
        let got = load_all(&sb_for(&f), &pack(&entries(&f), &[]));
        assert_eq!(got.table, f.table);
    }

    // --- bit flips, truncation, random input ---------------------------------------------------------------

    /// Every bit that a CRC covers, in every segment of the chain, flipped:
    /// the segment is refused, and the right image is then taken.
    fn every_bit_flip_is_refused(f: &Fix, breaks: &[usize]) {
        let good = pack(&entries(f), breaks);
        let sb = sb_for(f);
        let reference = load_all(&sb, &good);
        for k in 0..good.imgs.len() {
            // The header, then each entry up to the end of the last one.
            for at in 0..good.fills[k] as usize {
                for bit in 0..8 {
                    let mut ld = CkptLoad::new(&sb).expect("checkpoint");
                    for img in &good.imgs[..k] {
                        ld.add(img).expect("good segment");
                    }
                    let mut img = good.imgs[k].clone();
                    img[at] ^= 1 << bit;
                    assert!(
                        ld.add(&img).is_err(),
                        "segment {k}, byte {at}, bit {bit} was accepted"
                    );
                    let mut last = Err(String::new());
                    for img in &good.imgs[k..] {
                        last = ld.add(img);
                    }
                    assert_eq!(last, Ok(LoadStep::Done));
                    if at % 97 == 0 && bit == 0 {
                        same(&ld.finish(), &reference);
                    }
                }
            }
        }
    }

    #[test]
    fn a_bit_flip_in_a_small_checkpoint_is_refused_and_the_right_image_taken() {
        // 64 buckets, 12 slots in a bucket: one page and 5 overflow slots.
        let f = fixture(64, &[(3, 12), (40, 2)], 3);
        assert_eq!(kinds(&entries(&f)), [1, 2, 3, 4, 5]);
        every_bit_flip_is_refused(&f, &[]);
    }

    #[test]
    fn a_bit_flip_in_a_chain_of_two_segments_is_refused() {
        let f = fixture(64, &[(3, 12), (40, 2)], 3);
        every_bit_flip_is_refused(&f, &[2]);
    }

    #[test]
    fn a_truncated_checkpoint_is_refused() {
        let f = fixture(64, &[(3, 12), (40, 2)], 3);
        let good = pack(&entries(&f), &[]);
        let sb = sb_for(&f);
        let fill = good.fills[0] as usize;
        // Everything from `cut` on is zero, as after a lost write.
        for cut in (SEG_HDR as usize..fill).step_by(8) {
            let mut img = good.imgs[0].clone();
            img[cut..].fill(0);
            refused(&sb, &good, 0, &img);
        }
        // The image stops where the entries stop.
        refused(&sb, &good, 0, &good.imgs[0][..fill]);
        // The end entry of the second segment lost.
        let two = pack(&entries(&f), &[3]);
        let mut img = two.imgs[1].clone();
        let at = two.fills[1] as usize - 16;
        img[at..].fill(0);
        refused(&sb, &two, 1, &img);
    }

    /// Acceptance 15: fewer than 16 bytes left in a segment, or 16 bytes of 0,
    /// move the reader to the next segment.
    #[test]
    fn the_end_of_a_segment_moves_the_reader_on() {
        // 254 pages and the header take 1_044_512 bytes of a segment and
        // leave 4064: a kind 2 entry of k slots and a table chunk of n
        // entries leave 4064 - (16 + 8k) - (16 + 32n) bytes.
        let nb = 254 * 64;
        for (k, n, left) in [(4u32, 125usize, 0u32), (3, 125, 8), (0, 126, 16)] {
            let f = fixture(nb, &[(253 * 64, 7 + k)], 130);
            assert_eq!(f.ix.main_pages(), 254);
            // The table in two chunks: `n` entries, then the rest as chunk 1.
            let mut e = entries_with(&f, &[], &f.state, |_, _, _| {});
            let tail = e.split_off(e.len() - 2);
            assert_eq!(kinds(&tail), [4, 5]);
            let mut q = VecDeque::new();
            encode_seg_table(&f.table[..n], &mut q);
            encode_seg_table(&f.table[n..], &mut q);
            let mut chunks: Vec<Vec<u8>> = q.into_iter().collect();
            assert_eq!(chunks.len(), 2);
            chunks[1] = with_id(&chunks[1], 1);
            e.extend(chunks);
            e.extend(tail);

            let b = pack(&e, &[]);
            assert_eq!(b.imgs.len(), 2, "k {k}, n {n}");
            assert_eq!(b.fills[0], SEG_SIZE - left, "k {k}, n {n}");
            let got = load_all(&sb_for(&f), &b);
            assert_eq!(got.table, f.table);
            assert_eq!(got.index.used_slots(), f.ix.used_slots());
            assert_eq!(pages_of(&got.index), pages_of(&f.ix));
            assert_eq!(got.chain, b.ids);
        }
    }

    #[test]
    fn nothing_after_done_and_no_load_without_a_pointer() {
        let f = default_fix();
        let good = pack(&entries(&f), &[]);
        let mut ld = CkptLoad::new(&sb_for(&f)).expect("checkpoint");
        assert_eq!(ld.add(&good.imgs[0]), Ok(LoadStep::Done));
        assert!(ld.add(&good.imgs[0]).is_err());
        let mut sb = sb_for(&f);
        sb.ckpt_first_seg = None;
        assert!(CkptLoad::new(&sb).is_none());
    }

    #[test]
    fn random_images_never_panic() {
        let f = default_fix();
        let good = pack(&entries(&f), &[2, 5]);
        assert_eq!(good.imgs.len(), 3);
        let mut rng = Rng(0xC0FFEE);
        for round in 0..600u32 {
            // Random geometry: the reader must cope with any superblock too.
            let mut sb = sb_for(&f);
            if round % 3 == 0 {
                sb.nbuckets = rng.below(400) as u32;
            }
            if round % 5 == 0 {
                sb.ssd_segs = 1 + rng.below(5000) as u32;
            }
            let Some(mut ld) = CkptLoad::new(&sb) else {
                continue;
            };
            for k in 0..6 {
                let mut img: Vec<u8> = match rng.below(8) {
                    0 => (0..SEG_SIZE as usize).map(|_| rng.next() as u8).collect(),
                    1 => {
                        // A valid header over a random body.
                        let mut v = vec![0u8; SEG_SIZE as usize];
                        let n = rng.below(20_000) as usize;
                        for b in &mut v[64..64 + n] {
                            *b = rng.next() as u8;
                        }
                        let h = header(ld.seg().0, ld.chain.len() as u64 + 1, Some(IDS[1]));
                        encode_seg_header(&h, &mut v);
                        v
                    }
                    _ => good.imgs[k % 3].clone(),
                };
                for _ in 0..rng.below(4) {
                    let at = rng.below(u64::from(good.fills[k % 3]) + 100) as usize;
                    img[at] = rng.next() as u8;
                }
                if rng.below(20) == 0 {
                    let cut = rng.below(img.len() as u64) as usize;
                    img.truncate(cut);
                }
                // Whatever the result, the loader stays usable.
                match ld.add(&img) {
                    Ok(LoadStep::Done) => break,
                    Ok(LoadStep::More(s)) => assert_eq!(ld.seg(), s),
                    Err(m) => assert!(!m.is_empty()),
                }
            }
        }
    }
}
