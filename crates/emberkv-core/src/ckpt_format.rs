//! Codec of the entries of a checkpoint (`docs/formats.md` sections 9.1 to
//! 9.4): pure functions on bytes. No `Shard`, no I/O, no clock.
//!
//! The decoder's input is untrusted (a disk image after a crash, or a bit
//! flip): every length and count is checked against the slice it indexes
//! before it is used, all arithmetic is checked, and nothing is allocated
//! with a size read from the input. `decode_entry` borrows the body from the
//! image and copies nothing.
//!
//! The segment header, the walk over the chain and the counts that must match
//! the state entry belong to the loader (T-6.3 A); this file stops at one
//! entry.

// The writer (T-6.2 B) and the loader (T-6.3 A) are the callers of this file.
#![allow(dead_code)]

use std::collections::VecDeque;

use emberkv_hash::Crc32c;

use crate::consts::{BLOCK, CKPT_OVF_SLOTS_MAX, CKPT_SEGTAB_MAX, SEG_HDR};
use crate::index::PAGE_WORDS;
use crate::segtab::SegState;
use crate::types::{Lsn, SegId, Stream};

/// Size of an entry header (`formats.md` section 9.1).
pub(crate) const ENTRY_HDR: u32 = 16;
/// Size of one entry of the segment table (section 9.3).
pub(crate) const SEG_ENTRY_LEN: usize = 32;
/// Size of the body of the state entry (section 9.4).
pub(crate) const STATE_LEN: usize = 64;

// Entry kinds (section 9.1).
const KIND_MAIN: u8 = 1;
const KIND_OVERFLOW: u8 = 2;
pub(crate) const KIND_SEGTAB: u8 = 3;
const KIND_STATE: u8 = 4;
const KIND_END: u8 = 5;

/// Bytes of the body of a main page: 64 buckets of 64 bytes.
const MAIN_BODY_LEN: usize = PAGE_WORDS * 8;
/// Bytes of a slot word.
const WORD_LEN: usize = 8;
/// Longest body of kind 2 and of kind 3.
const OVF_BODY_MAX: usize = CKPT_OVF_SLOTS_MAX as usize * WORD_LEN;
const SEGTAB_BODY_MAX: usize = CKPT_SEGTAB_MAX as usize * SEG_ENTRY_LEN;

// Byte positions in the header.
const H_LEN: usize = 4;
const H_ID: usize = 8;
const H_CRC: usize = 12;
/// The CRC covers header bytes `0..H_CRC` and the body.
const H_COVERED: usize = H_CRC;

// Byte positions in a table entry (section 9.3).
const E_SEG: usize = 0;
const E_STATE: usize = 4;
const E_STREAM: usize = 5;
const E_RESERVED: usize = 6;
const E_FILL: usize = 8;
const E_REC_TOTAL: usize = 12;
const E_REC_LIVE: usize = 16;
const E_MAX_EXPIRE: usize = 20;
const E_SEG_SEQ: usize = 24;

// Byte positions in the state body (section 9.4).
const S_CKPT_LSN: usize = 0;
const S_NEXT_LSN: usize = 8;
const S_NEXT_SEG_SEQ: usize = 16;
const S_REPLAY_SEG: usize = 24;
const S_REPLAY_OFF: usize = 28;
const S_WALL_FLOOR: usize = 32;
const S_N_MAIN: usize = 36;
const S_N_OVF: usize = 40;
const S_N_SEG: usize = 44;
const S_HAS_CACHE: usize = 48;
const S_RESERVED: usize = 49;
const S_EPOCH: usize = 52;
const S_CHAIN_SEQ: usize = 56;

const _: () = assert!(S_CHAIN_SEQ + 8 == STATE_LEN && E_SEG_SEQ + 8 == SEG_ENTRY_LEN);
const _: () = assert!(ENTRY_HDR as usize == H_CRC + 4);

/// One entry of the segment table (`formats.md` section 9.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SegEntry {
    pub seg: SegId,
    pub state: SegState,
    pub stream: Stream,
    pub fill: u32,
    pub rec_total: u32,
    pub rec_live: u32,
    pub max_expire: u32,
    pub seg_seq: u64,
}

/// The state entry (`formats.md` section 9.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CkptState {
    pub ckpt_lsn: Lsn,
    pub next_lsn: Lsn,
    pub next_seg_seq: u64,
    pub replay_seg: SegId,
    pub replay_off: u32,
    pub replay_chain_seq: u64,
    pub wall_floor: u32,
    pub n_main_pages: u32,
    pub n_overflow_slots: u32,
    pub n_seg_entries: u32,
    pub has_cache: bool,
    pub epoch: u32,
}

/// A decoded entry. Bodies borrow the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CkptEntry<'a> {
    /// 4096 bytes.
    MainPage {
        page: u32,
        body: &'a [u8],
    },
    /// 8 to `CKPT_OVF_SLOTS_MAX * 8` bytes, a multiple of 8.
    Overflow {
        page: u32,
        body: &'a [u8],
    },
    /// 32 to `CKPT_SEGTAB_MAX * 32` bytes, a multiple of 32.
    SegTable {
        chunk: u32,
        body: &'a [u8],
    },
    State(CkptState),
    End,
}

/// Why an entry (or a table entry) is not valid. The order of the checks is
/// the order of this list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryError {
    /// The body (or the table entry asked for) does not fit in what is there.
    TooShort,
    /// `kind` is not 1 to 5.
    BadKind,
    /// A reserved byte is not 0.
    BadReserved,
    /// `len` is not a length that kind can have.
    BadLength,
    /// The CRC does not match.
    BadCrc,
    /// A field has a value it cannot have (state or stream code,
    /// `replay_off`, `has_cache`).
    BadValue,
}

// ---------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------

/// CRC32C of header bytes 0 to 11 and the body (section 9.1).
fn entry_crc(head: &[u8], body: &[u8]) -> u32 {
    let mut c = Crc32c::new();
    c.update(head);
    c.update(body);
    c.finish()
}

/// One whole entry: header, body, zero padding up to a multiple of 8.
fn push_entry(kind: u8, id: u32, body: &[u8], out: &mut VecDeque<Vec<u8>>) {
    // Every body this file builds is at most 64 KiB.
    let len = u32::try_from(body.len()).unwrap_or(u32::MAX);
    let mut e = Vec::with_capacity(ENTRY_HDR as usize + body.len() + WORD_LEN);
    e.push(kind);
    e.extend_from_slice(&[0; 3]);
    e.extend_from_slice(&len.to_le_bytes());
    e.extend_from_slice(&id.to_le_bytes());
    let crc = entry_crc(&e[..H_COVERED], body);
    e.extend_from_slice(&crc.to_le_bytes());
    e.extend_from_slice(body);
    e.resize(e.len().next_multiple_of(WORD_LEN), 0);
    out.push_back(e);
}

fn words_to_bytes(words: &[u64]) -> Vec<u8> {
    let mut b = Vec::with_capacity(words.len() * WORD_LEN);
    for w in words {
        b.extend_from_slice(&w.to_le_bytes());
    }
    b
}

/// Kind 1: the 4096 bytes of main page `page`.
pub(crate) fn encode_main_page(page: u32, words: &[u64; PAGE_WORDS], out: &mut VecDeque<Vec<u8>>) {
    push_entry(KIND_MAIN, page, &words_to_bytes(words), out);
}

/// Kind 2: one entry per `CKPT_OVF_SLOTS_MAX` slots; nothing for an empty slice.
pub(crate) fn encode_overflow(page: u32, slots: &[u64], out: &mut VecDeque<Vec<u8>>) {
    for part in slots.chunks(CKPT_OVF_SLOTS_MAX as usize) {
        push_entry(KIND_OVERFLOW, page, &words_to_bytes(part), out);
    }
}

fn seg_entry_bytes(e: &SegEntry, b: &mut Vec<u8>) {
    b.extend_from_slice(&e.seg.0.to_le_bytes());
    b.push(e.state as u8);
    b.push(e.stream.code());
    b.extend_from_slice(&[0; 2]);
    b.extend_from_slice(&e.fill.to_le_bytes());
    b.extend_from_slice(&e.rec_total.to_le_bytes());
    b.extend_from_slice(&e.rec_live.to_le_bytes());
    b.extend_from_slice(&e.max_expire.to_le_bytes());
    b.extend_from_slice(&e.seg_seq.to_le_bytes());
}

/// Kind 3: one entry per `CKPT_SEGTAB_MAX` table entries, ids 0, 1, 2, ...
pub(crate) fn encode_seg_table(entries: &[SegEntry], out: &mut VecDeque<Vec<u8>>) {
    for (chunk, part) in entries.chunks(CKPT_SEGTAB_MAX as usize).enumerate() {
        let mut body = Vec::with_capacity(part.len() * SEG_ENTRY_LEN);
        for e in part {
            seg_entry_bytes(e, &mut body);
        }
        // A table has at most MAX_SSD_SEGS entries: the chunk number fits.
        let id = u32::try_from(chunk).unwrap_or(u32::MAX);
        push_entry(KIND_SEGTAB, id, &body, out);
    }
}

/// Kind 4.
pub(crate) fn encode_state(s: &CkptState, out: &mut VecDeque<Vec<u8>>) {
    let mut b = Vec::with_capacity(STATE_LEN);
    b.extend_from_slice(&s.ckpt_lsn.to_le_bytes());
    b.extend_from_slice(&s.next_lsn.to_le_bytes());
    b.extend_from_slice(&s.next_seg_seq.to_le_bytes());
    b.extend_from_slice(&s.replay_seg.0.to_le_bytes());
    b.extend_from_slice(&s.replay_off.to_le_bytes());
    b.extend_from_slice(&s.wall_floor.to_le_bytes());
    b.extend_from_slice(&s.n_main_pages.to_le_bytes());
    b.extend_from_slice(&s.n_overflow_slots.to_le_bytes());
    b.extend_from_slice(&s.n_seg_entries.to_le_bytes());
    b.push(u8::from(s.has_cache));
    b.extend_from_slice(&[0; 3]);
    b.extend_from_slice(&s.epoch.to_le_bytes());
    b.extend_from_slice(&s.replay_chain_seq.to_le_bytes());
    push_entry(KIND_STATE, 0, &b, out);
}

/// Kind 5.
pub(crate) fn encode_end(out: &mut VecDeque<Vec<u8>>) {
    push_entry(KIND_END, 0, &[], out);
}

// ---------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------

fn u32_at(b: &[u8], at: usize) -> u32 {
    let mut a = [0u8; 4];
    if let Some(s) = b.get(at..at + 4) {
        a.copy_from_slice(s);
    }
    u32::from_le_bytes(a)
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    if let Some(s) = b.get(at..at + 8) {
        a.copy_from_slice(s);
    }
    u64::from_le_bytes(a)
}

/// Is `len` a body length that `kind` can have?
fn len_ok(kind: u8, len: usize) -> bool {
    match kind {
        KIND_MAIN => len == MAIN_BODY_LEN,
        KIND_OVERFLOW => (WORD_LEN..=OVF_BODY_MAX).contains(&len) && len.is_multiple_of(WORD_LEN),
        KIND_SEGTAB => {
            (SEG_ENTRY_LEN..=SEGTAB_BODY_MAX).contains(&len) && len.is_multiple_of(SEG_ENTRY_LEN)
        }
        KIND_STATE => len == STATE_LEN,
        KIND_END => len == 0,
        _ => false,
    }
}

fn decode_state(b: &[u8]) -> Result<CkptState, EntryError> {
    if b.len() != STATE_LEN {
        return Err(EntryError::BadLength);
    }
    if b[S_RESERVED..S_EPOCH].iter().any(|&x| x != 0) {
        return Err(EntryError::BadReserved);
    }
    let replay_off = u32_at(b, S_REPLAY_OFF);
    if !replay_off.is_multiple_of(8) || replay_off < SEG_HDR {
        return Err(EntryError::BadValue);
    }
    let has_cache = match b[S_HAS_CACHE] {
        0 => false,
        1 => true,
        _ => return Err(EntryError::BadValue),
    };
    Ok(CkptState {
        ckpt_lsn: u64_at(b, S_CKPT_LSN),
        next_lsn: u64_at(b, S_NEXT_LSN),
        next_seg_seq: u64_at(b, S_NEXT_SEG_SEQ),
        replay_seg: SegId(u32_at(b, S_REPLAY_SEG)),
        replay_off,
        replay_chain_seq: u64_at(b, S_CHAIN_SEQ),
        wall_floor: u32_at(b, S_WALL_FLOOR),
        n_main_pages: u32_at(b, S_N_MAIN),
        n_overflow_slots: u32_at(b, S_N_OVF),
        n_seg_entries: u32_at(b, S_N_SEG),
        has_cache,
        epoch: u32_at(b, S_EPOCH),
    })
}

/// The entry at `at` of a segment image and the offset after it, padding
/// included. `Ok(None)`: go to the next segment (fewer than 16 bytes left, or
/// 16 bytes of 0). Any content of `image` and any `at` is valid input.
pub(crate) fn decode_entry(
    image: &[u8],
    at: u32,
) -> Result<Option<(CkptEntry<'_>, u32)>, EntryError> {
    let start = at as usize;
    let Some(rest) = image.get(start..) else {
        return Ok(None);
    };
    let Some((head, tail)) = rest.split_first_chunk::<{ ENTRY_HDR as usize }>() else {
        return Ok(None);
    };
    if head.iter().all(|&b| b == 0) {
        return Ok(None);
    }
    let kind = head[0];
    if !(KIND_MAIN..=KIND_END).contains(&kind) {
        return Err(EntryError::BadKind);
    }
    if head[1..H_LEN].iter().any(|&b| b != 0) {
        return Err(EntryError::BadReserved);
    }
    let len = u32_at(head, H_LEN) as usize;
    if !len_ok(kind, len) {
        return Err(EntryError::BadLength);
    }
    let body = tail.get(..len).ok_or(EntryError::TooShort)?;
    if entry_crc(&head[..H_COVERED], body) != u32_at(head, H_CRC) {
        return Err(EntryError::BadCrc);
    }
    let id = u32_at(head, H_ID);
    let entry = match kind {
        KIND_MAIN => CkptEntry::MainPage { page: id, body },
        KIND_OVERFLOW => CkptEntry::Overflow { page: id, body },
        KIND_SEGTAB => {
            // Every row is checked here (section 9.3), not only by whoever
            // reads the rows later.
            for i in 0..len / SEG_ENTRY_LEN {
                seg_entry_at(body, i)?;
            }
            CkptEntry::SegTable { chunk: id, body }
        }
        KIND_STATE => CkptEntry::State(decode_state(body)?),
        _ => CkptEntry::End,
    };
    // Every valid length is a multiple of 8, so the padding is empty; the
    // rounding keeps the rule of section 9.1 if a kind ever gets another
    // length. It rounds the length of the entry, whatever `at` is.
    let end = (ENTRY_HDR as usize)
        .checked_add(len)
        .and_then(|e| e.checked_next_multiple_of(WORD_LEN))
        .and_then(|e| e.checked_add(start))
        .and_then(|e| u32::try_from(e).ok())
        .ok_or(EntryError::TooShort)?;
    Ok(Some((entry, end)))
}

/// Entry `i` of the body of a `SegTable`.
pub(crate) fn seg_entry_at(body: &[u8], i: usize) -> Result<SegEntry, EntryError> {
    let from = i.checked_mul(SEG_ENTRY_LEN).ok_or(EntryError::TooShort)?;
    let to = from
        .checked_add(SEG_ENTRY_LEN)
        .ok_or(EntryError::TooShort)?;
    let b = body.get(from..to).ok_or(EntryError::TooShort)?;
    if b[E_RESERVED..E_FILL].iter().any(|&x| x != 0) {
        return Err(EntryError::BadReserved);
    }
    let state = match b[E_STATE] {
        0 => SegState::Free,
        1 => SegState::Reserved,
        2 => SegState::Open,
        3 => SegState::Sealed,
        4 => SegState::PendingFree,
        _ => return Err(EntryError::BadValue),
    };
    // The table holds SSD segments only (section 9.3).
    let stream = match Stream::from_code(b[E_STREAM]) {
        Some(Stream::RamNew | Stream::RamHot) | None => return Err(EntryError::BadValue),
        Some(s) => s,
    };
    let seg = SegId(u32_at(b, E_SEG));
    if seg.is_ram_only() {
        return Err(EntryError::BadValue);
    }
    Ok(SegEntry {
        seg,
        state,
        stream,
        fill: u32_at(b, E_FILL),
        rec_total: u32_at(b, E_REC_TOTAL),
        rec_live: u32_at(b, E_REC_LIVE),
        max_expire: u32_at(b, E_MAX_EXPIRE),
        seg_seq: u64_at(b, E_SEG_SEQ),
    })
}

/// The words of a `MainPage` or `Overflow` body.
pub(crate) fn slot_words(body: &[u8]) -> impl Iterator<Item = u64> + '_ {
    body.as_chunks::<WORD_LEN>()
        .0
        .iter()
        .map(|c| u64::from_le_bytes(*c))
}

/// Length that the `Write` of a segment with `fill` bytes covers
/// (`formats.md` section 9.1), for the writer and the tests.
pub(crate) fn write_len(fill: u32) -> u32 {
    // Clamp first: for a fill near u32::MAX the rounding would overflow.
    fill.min(crate::consts::SEG_SIZE)
        .saturating_add(ENTRY_HDR)
        .next_multiple_of(BLOCK)
        .min(crate::consts::SEG_SIZE)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Samples computed by hand from `formats.md` 9.1 to 9.4. Each header is
    // kind, 3 zero bytes, len, id, crc, all little-endian; the CRCs come from
    // an independent bitwise CRC32C (polynomial 0x82F63B78, check value
    // 0xE3069283 for "123456789") run over header bytes 0..12 and the body.
    // None of these arrays was produced by the encoder.

    /// Kind 5: len 0, id 0.
    const END_ENTRY: [u8; 16] = [
        0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xAD, 0x31, 0xD6,
        0xDF,
    ];

    /// Kind 4: ckpt_lsn 1000, next_lsn 1500, next_seg_seq 77, replay_seg 5,
    /// replay_off 4104, wall_floor 1_700_000_000, n_main_pages 16,
    /// n_overflow_slots 9, n_seg_entries 12, has_cache 1, epoch 3,
    /// replay_chain_seq 42.
    const STATE_ENTRY: [u8; 80] = [
        0x04, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xB5, 0x30, 0xDE,
        0xE7, // header
        0xE8, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ckpt_lsn
        0xDC, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // next_lsn
        0x4D, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // next_seg_seq
        0x05, 0x00, 0x00, 0x00, // replay_seg
        0x08, 0x10, 0x00, 0x00, // replay_off
        0x00, 0xF1, 0x53, 0x65, // wall_floor
        0x10, 0x00, 0x00, 0x00, // n_main_pages
        0x09, 0x00, 0x00, 0x00, // n_overflow_slots
        0x0C, 0x00, 0x00, 0x00, // n_seg_entries
        0x01, 0x00, 0x00, 0x00, // has_cache and 3 reserved bytes
        0x03, 0x00, 0x00, 0x00, // epoch
        0x2A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // replay_chain_seq
    ];

    /// Kind 3, chunk 0, two table entries: seg 0 Open D0 fill 8192
    /// total 100 live 90 expire 0 seq 7; seg 9 Sealed C3 fill 1 MiB total 2000
    /// live 1500 expire 1_700_003_600 seq 0x1_0000_0002.
    const SEGTAB_ENTRY: [u8; 80] = [
        0x03, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x8D, 0xAE, 0xD6,
        0x70, // header
        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x20, 0x00, 0x00, 0x64, 0x00, 0x00,
        0x00, 0x5A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, // entry 0
        0x09, 0x00, 0x00, 0x00, 0x03, 0x0B, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0xD0, 0x07, 0x00,
        0x00, 0xDC, 0x05, 0x00, 0x00, 0x10, 0xFF, 0x53, 0x65, 0x02, 0x00, 0x00, 0x00, 0x01, 0x00,
        0x00, 0x00, // entry 1
    ];

    /// Kind 2, page 7, three slots.
    const OVF_ENTRY: [u8; 40] = [
        0x02, 0x00, 0x00, 0x00, 0x18, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x6C, 0xC4, 0x23,
        0x70, // header
        0xEF, 0xCD, 0xAB, 0x89, 0x67, 0x45, 0x23, 0x01, // 0x0123456789ABCDEF
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 1
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, // u64::MAX
    ];

    /// Kind 1, page 3, len 4096; the CRC is over this header and the body
    /// below.
    const MAIN_HDR: [u8; 16] = [
        0x01, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0xB3, 0xD6, 0x0C,
        0x87,
    ];

    /// The body of the main sample: word `w` is `(w + 1) * 0x0101010101`.
    fn main_word(w: usize) -> u64 {
        (w as u64 + 1) * 0x0001_0101_0101
    }

    fn main_sample() -> Vec<u8> {
        let mut e = MAIN_HDR.to_vec();
        for w in 0..PAGE_WORDS {
            e.extend_from_slice(&main_word(w).to_le_bytes());
        }
        e
    }

    fn state_sample() -> CkptState {
        CkptState {
            ckpt_lsn: 1000,
            next_lsn: 1500,
            next_seg_seq: 77,
            replay_seg: SegId(5),
            replay_off: 4104,
            replay_chain_seq: 42,
            wall_floor: 1_700_000_000,
            n_main_pages: 16,
            n_overflow_slots: 9,
            n_seg_entries: 12,
            has_cache: true,
            epoch: 3,
        }
    }

    fn seg_samples() -> [SegEntry; 2] {
        [
            SegEntry {
                seg: SegId(0),
                state: SegState::Open,
                stream: Stream::D0,
                fill: 8192,
                rec_total: 100,
                rec_live: 90,
                max_expire: 0,
                seg_seq: 7,
            },
            SegEntry {
                seg: SegId(9),
                state: SegState::Sealed,
                stream: Stream::C(3),
                fill: 1_048_576,
                rec_total: 2000,
                rec_live: 1500,
                max_expire: 1_700_003_600,
                seg_seq: 0x1_0000_0002,
            },
        ]
    }

    /// splitmix64, as in `index.rs`: deterministic randomness without a dependency.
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

    fn one(q: &VecDeque<Vec<u8>>) -> &Vec<u8> {
        assert_eq!(q.len(), 1);
        &q[0]
    }

    // --- acceptance 1: fixed samples ------------------------------------------

    #[test]
    fn sample_end() {
        let mut q = VecDeque::new();
        encode_end(&mut q);
        assert_eq!(one(&q).as_slice(), &END_ENTRY);
        assert_eq!(decode_entry(&END_ENTRY, 0), Ok(Some((CkptEntry::End, 16))));
    }

    #[test]
    fn sample_state_has_every_field() {
        let mut q = VecDeque::new();
        encode_state(&state_sample(), &mut q);
        assert_eq!(one(&q).as_slice(), &STATE_ENTRY);
        assert_eq!(
            decode_entry(&STATE_ENTRY, 0),
            Ok(Some((CkptEntry::State(state_sample()), 80)))
        );
        // The other value of has_cache.
        let mut s = state_sample();
        s.has_cache = false;
        let mut q = VecDeque::new();
        encode_state(&s, &mut q);
        assert_eq!(one(&q)[64], 0);
        assert_eq!(
            decode_entry(one(&q), 0),
            Ok(Some((CkptEntry::State(s), 80)))
        );
    }

    #[test]
    fn sample_seg_table() {
        let mut q = VecDeque::new();
        encode_seg_table(&seg_samples(), &mut q);
        assert_eq!(one(&q).as_slice(), &SEGTAB_ENTRY);
        let Ok(Some((CkptEntry::SegTable { chunk, body }, next))) = decode_entry(&SEGTAB_ENTRY, 0)
        else {
            panic!("segment table sample did not decode");
        };
        assert_eq!((chunk, next, body.len()), (0, 80, 64));
        let [a, b] = seg_samples();
        assert_eq!(seg_entry_at(body, 0), Ok(a));
        assert_eq!(seg_entry_at(body, 1), Ok(b));
        assert_eq!(seg_entry_at(body, 2), Err(EntryError::TooShort));
        assert_eq!(seg_entry_at(body, usize::MAX), Err(EntryError::TooShort));
    }

    #[test]
    fn sample_overflow() {
        let slots = [0x0123_4567_89AB_CDEFu64, 1, u64::MAX];
        let mut q = VecDeque::new();
        encode_overflow(7, &slots, &mut q);
        assert_eq!(one(&q).as_slice(), &OVF_ENTRY);
        let Ok(Some((CkptEntry::Overflow { page, body }, next))) = decode_entry(&OVF_ENTRY, 0)
        else {
            panic!("overflow sample did not decode");
        };
        assert_eq!((page, next), (7, 40));
        assert_eq!(slot_words(body).collect::<Vec<_>>(), slots);
    }

    #[test]
    fn sample_main_page() {
        let sample = main_sample();
        assert_eq!(sample.len(), 16 + 4096);
        let mut words = [0u64; PAGE_WORDS];
        for (w, x) in words.iter_mut().enumerate() {
            *x = main_word(w);
        }
        let mut q = VecDeque::new();
        encode_main_page(3, &words, &mut q);
        assert_eq!(one(&q), &sample);
        let Ok(Some((CkptEntry::MainPage { page, body }, next))) = decode_entry(&sample, 0) else {
            panic!("main page sample did not decode");
        };
        assert_eq!((page, next, body.len()), (3, 4112, 4096));
        assert!(slot_words(body).eq(words.iter().copied()));
    }

    // --- acceptance 10: padding, ids and splits ---------------------------------

    fn all_whole(q: &VecDeque<Vec<u8>>) {
        for e in q {
            let len = u32_at(e, H_LEN) as usize;
            assert_eq!(e.len(), 16 + len);
            assert_eq!(e.len() % 8, 0, "entry not padded to a multiple of 8");
        }
    }

    #[test]
    fn overflow_split_and_ids() {
        let max = CKPT_OVF_SLOTS_MAX as usize;
        let mut q = VecDeque::new();
        encode_overflow(5, &[], &mut q);
        assert!(q.is_empty(), "no slot, no entry");
        encode_overflow(5, &vec![9; max], &mut q);
        assert_eq!(q.len(), 1);
        encode_overflow(6, &vec![9; max + 1], &mut q);
        assert_eq!(q.len(), 3);
        encode_overflow(7, &vec![9; 2 * max + 5], &mut q);
        assert_eq!(q.len(), 6);
        all_whole(&q);
        let mut lens = Vec::new();
        for e in &q {
            let Ok(Some((CkptEntry::Overflow { page, body }, next))) = decode_entry(e, 0) else {
                panic!("overflow entry did not decode");
            };
            assert_eq!(next as usize, e.len());
            lens.push((page, body.len() / 8));
        }
        assert_eq!(
            lens,
            [(5, max), (6, max), (6, 1), (7, max), (7, max), (7, 5)]
        );
    }

    #[test]
    fn seg_table_split_and_ids() {
        let max = CKPT_SEGTAB_MAX as usize;
        let mk = |n: usize| -> Vec<SegEntry> {
            (0..n)
                .map(|i| SegEntry {
                    seg: SegId(i as u32),
                    state: SegState::Sealed,
                    stream: Stream::D1,
                    fill: i as u32,
                    rec_total: 1,
                    rec_live: 1,
                    max_expire: 0,
                    seg_seq: i as u64 + 1,
                })
                .collect()
        };
        let mut q = VecDeque::new();
        encode_seg_table(&[], &mut q);
        assert!(q.is_empty());
        encode_seg_table(&mk(max), &mut q);
        assert_eq!(q.len(), 1);
        q.clear();
        let all = mk(2 * max + 1);
        encode_seg_table(&all, &mut q);
        all_whole(&q);
        let mut seen = Vec::new();
        let mut n = 0usize;
        for e in &q {
            let Ok(Some((CkptEntry::SegTable { chunk, body }, _))) = decode_entry(e, 0) else {
                panic!("table entry did not decode");
            };
            seen.push((chunk, body.len() / SEG_ENTRY_LEN));
            for i in 0..body.len() / SEG_ENTRY_LEN {
                assert_eq!(seg_entry_at(body, i), Ok(all[n]));
                n += 1;
            }
        }
        assert_eq!(seen, [(0, max), (1, max), (2, 1)]);
        assert_eq!(n, all.len());
    }

    #[test]
    fn entries_in_one_image_walk_in_order_with_any_padding() {
        // A page, its overflow, a table, the state and the end, one after the
        // other from offset 64, then zeros: the walk of the loader.
        let mut q = VecDeque::new();
        let mut words = [0u64; PAGE_WORDS];
        words[0] = 0xAA;
        encode_main_page(0, &words, &mut q);
        encode_overflow(0, &[1, 2, 3], &mut q);
        encode_seg_table(&seg_samples(), &mut q);
        encode_state(&state_sample(), &mut q);
        encode_end(&mut q);
        let mut image = vec![0xEEu8; 64];
        for e in &q {
            image.extend_from_slice(e);
        }
        image.extend_from_slice(&[0; 4096]);
        let mut at = 64u32;
        let mut kinds = Vec::new();
        while let Some((e, next)) = decode_entry(&image, at).expect("valid image") {
            assert!(next > at);
            kinds.push(match e {
                CkptEntry::MainPage { .. } => 1,
                CkptEntry::Overflow { .. } => 2,
                CkptEntry::SegTable { .. } => 3,
                CkptEntry::State(_) => 4,
                CkptEntry::End => 5,
            });
            at = next;
        }
        assert_eq!(kinds, [1, 2, 3, 4, 5]);
        // The 16 zero bytes after the last entry end the segment.
        assert_eq!(decode_entry(&image, at), Ok(None));
    }

    #[test]
    fn no_entry_at_the_end_of_a_segment() {
        let image = [0x55u8; 40];
        assert_eq!(decode_entry(&image, 25), Ok(None), "15 bytes left");
        assert_eq!(decode_entry(&image, 40), Ok(None));
        assert_eq!(decode_entry(&image, 41), Ok(None));
        assert_eq!(decode_entry(&image, u32::MAX), Ok(None));
        assert_eq!(decode_entry(&[], 0), Ok(None));
        assert_eq!(decode_entry(&[0; 16], 0), Ok(None), "16 bytes of 0");
        assert_eq!(decode_entry(&[0; 100], 3), Ok(None));
        // 16 bytes that are not all 0 are an entry, and a wrong one.
        let mut h = [0u8; 16];
        h[15] = 1;
        assert_eq!(decode_entry(&h, 0), Err(EntryError::BadKind));
    }

    #[test]
    fn write_len_covers_the_zero_header_after_the_last_entry() {
        assert_eq!(write_len(64), 4096);
        assert_eq!(write_len(4080), 4096);
        assert_eq!(write_len(4081), 8192, "fill + 16 passes the block");
        assert_eq!(write_len(4096), 8192, "fill on a block boundary");
        assert_eq!(write_len(1_048_576), 1_048_576);
        assert_eq!(write_len(1_048_570), 1_048_576);
    }

    // --- the order of the checks --------------------------------------------------

    /// A header with the given fields and the right CRC for `body`.
    fn with_crc(kind: u8, reserved: [u8; 3], len: u32, id: u32, body: &[u8]) -> Vec<u8> {
        let mut e = vec![kind, reserved[0], reserved[1], reserved[2]];
        e.extend_from_slice(&len.to_le_bytes());
        e.extend_from_slice(&id.to_le_bytes());
        let crc = entry_crc(&e, body);
        e.extend_from_slice(&crc.to_le_bytes());
        e.extend_from_slice(body);
        e
    }

    #[test]
    fn checks_run_in_the_documented_order() {
        // Kind first, even with everything else wrong.
        for kind in [0u8, 6, 7, 0x80, 0xFF] {
            let e = with_crc(kind, [1, 0, 0], 3, 0, &[1, 2, 3]);
            assert_eq!(decode_entry(&e, 0), Err(EntryError::BadKind));
        }
        // Reserved before length.
        for r in [[1, 0, 0], [0, 1, 0], [0, 0, 1], [0xFF; 3]] {
            let e = with_crc(5, r, 7, 0, &[]);
            assert_eq!(decode_entry(&e, 0), Err(EntryError::BadReserved));
        }
        // Length before room: len is wrong for the kind, though it also does not fit.
        assert_eq!(
            decode_entry(&with_crc(5, [0; 3], 8, 0, &[]), 0),
            Err(EntryError::BadLength)
        );
        assert_eq!(
            decode_entry(&with_crc(1, [0; 3], 4095, 0, &[]), 0),
            Err(EntryError::BadLength)
        );
        // Room before CRC: right length for the kind, body missing.
        let e = with_crc(4, [0; 3], 64, 0, &[0; 10]);
        assert_eq!(decode_entry(&e, 0), Err(EntryError::TooShort));
        // CRC before values: a state with a bad has_cache and a bad CRC is BadCrc.
        let mut bad = STATE_ENTRY;
        bad[16 + S_HAS_CACHE] = 2;
        assert_eq!(decode_entry(&bad, 0), Err(EntryError::BadCrc));
    }

    #[test]
    fn lengths_each_kind_accepts() {
        let ok = |kind: u8, len: usize| {
            let body = vec![0u8; len];
            let e = with_crc(kind, [0; 3], len as u32, 0, &body);
            // A bad value inside a state body is not a length problem.
            !matches!(
                decode_entry(&e, 0),
                Err(EntryError::BadLength | EntryError::TooShort)
            )
        };
        let (ovf, tab) = (OVF_BODY_MAX, SEGTAB_BODY_MAX);
        assert!(ok(1, 4096) && !ok(1, 4088) && !ok(1, 4104) && !ok(1, 0));
        assert!(ok(2, 8) && ok(2, 16) && ok(2, ovf));
        assert!(!ok(2, 0) && !ok(2, 4) && !ok(2, 12) && !ok(2, ovf + 8));
        assert!(ok(3, 32) && ok(3, 64) && ok(3, tab));
        assert!(!ok(3, 0) && !ok(3, 8) && !ok(3, 40) && !ok(3, tab + 32));
        assert!(ok(4, 64) && !ok(4, 63) && !ok(4, 72) && !ok(4, 0));
        assert!(ok(5, 0) && !ok(5, 8));
        // A huge len must not allocate or overflow.
        for len in [u32::MAX, u32::MAX - 7, 1 << 31] {
            for kind in 1..=5 {
                let e = with_crc(kind, [0; 3], len, 0, &[]);
                assert_eq!(decode_entry(&e, 0), Err(EntryError::BadLength));
            }
        }
    }

    #[test]
    fn state_values_are_checked_after_the_crc() {
        let with_state = |f: &dyn Fn(&mut Vec<u8>)| -> Vec<u8> {
            let mut body = STATE_ENTRY[16..].to_vec();
            f(&mut body);
            with_crc(4, [0; 3], 64, 0, &body)
        };
        let off = |v: u32| {
            move |b: &mut Vec<u8>| {
                b[S_REPLAY_OFF..S_REPLAY_OFF + 4].copy_from_slice(&v.to_le_bytes())
            }
        };
        // replay_off: a multiple of 8, at least 64.
        for v in [0u32, 8, 56, 65, 4100, 4103] {
            assert_eq!(
                decode_entry(&with_state(&off(v)), 0),
                Err(EntryError::BadValue),
                "replay_off {v}"
            );
        }
        for v in [64u32, 72, 4096, 1_048_568] {
            assert!(
                decode_entry(&with_state(&off(v)), 0).is_ok(),
                "replay_off {v}"
            );
        }
        for v in [2u8, 3, 0x80, 0xFF] {
            assert_eq!(
                decode_entry(&with_state(&|b| b[S_HAS_CACHE] = v), 0),
                Err(EntryError::BadValue)
            );
        }
        for i in S_RESERVED..S_EPOCH {
            assert_eq!(
                decode_entry(&with_state(&|b| b[i] = 1), 0),
                Err(EntryError::BadReserved)
            );
        }
        // The rest of the fields take any value.
        let e = with_state(&|b| {
            b[S_CKPT_LSN..S_CKPT_LSN + 8].fill(0xFF);
            b[S_REPLAY_SEG..S_REPLAY_SEG + 4].fill(0xFF);
            b[S_EPOCH..S_EPOCH + 4].fill(0xFF);
        });
        assert!(decode_entry(&e, 0).is_ok());
    }

    #[test]
    fn seg_table_entry_values() {
        let mut base = Vec::new();
        seg_entry_bytes(&seg_samples()[0], &mut base);
        let check = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut b = base.clone();
            f(&mut b);
            seg_entry_at(&b, 0)
        };
        assert!(check(&|_| {}).is_ok());
        for s in 0..=4u8 {
            assert!(check(&|b| b[E_STATE] = s).is_ok());
        }
        for s in [5u8, 6, 0x80, 0xFF] {
            assert_eq!(check(&|b| b[E_STATE] = s), Err(EntryError::BadValue));
        }
        // Valid stream codes: D0..D2, C0..C7, CKPT. Not RAM streams, not holes.
        for s in [0u8, 1, 2, 8, 15, 16] {
            assert!(check(&|b| b[E_STREAM] = s).is_ok(), "stream {s}");
        }
        for s in [3u8, 7, 17, 31, 32, 33, 34, 255] {
            assert_eq!(
                check(&|b| b[E_STREAM] = s),
                Err(EntryError::BadValue),
                "stream {s}"
            );
        }
        assert_eq!(check(&|b| b[E_RESERVED] = 1), Err(EntryError::BadReserved));
        assert_eq!(
            check(&|b| b[E_RESERVED + 1] = 1),
            Err(EntryError::BadReserved)
        );
        // A segment id that lives only in RAM cannot be in the table.
        assert_eq!(
            check(&|b| b[E_SEG..E_SEG + 4]
                .copy_from_slice(&crate::consts::RAM_SEG_BASE.to_le_bytes())),
            Err(EntryError::BadValue)
        );
        // A short body.
        assert_eq!(seg_entry_at(&base[..31], 0), Err(EntryError::TooShort));
        assert_eq!(seg_entry_at(&[], 0), Err(EntryError::TooShort));
    }

    // --- untrusted input ----------------------------------------------------------

    /// Every encoded entry type, for the bit and length tests.
    fn all_samples() -> Vec<Vec<u8>> {
        let mut q = VecDeque::new();
        let mut words = [0u64; PAGE_WORDS];
        for (w, x) in words.iter_mut().enumerate() {
            *x = main_word(w);
        }
        encode_main_page(3, &words, &mut q);
        encode_overflow(7, &[0x0123_4567_89AB_CDEF, 1, u64::MAX], &mut q);
        encode_seg_table(&seg_samples(), &mut q);
        encode_state(&state_sample(), &mut q);
        encode_end(&mut q);
        q.into_iter().collect()
    }

    #[test]
    fn every_bit_flip_of_the_header_or_the_body_is_an_error() {
        for e in all_samples() {
            assert!(
                decode_entry(&e, 0).is_ok(),
                "sample is valid before the flips"
            );
            for bit in 0..e.len() * 8 {
                let mut f = e.clone();
                f[bit / 8] ^= 1 << (bit % 8);
                assert!(
                    decode_entry(&f, 0).is_err(),
                    "kind {} bit {bit} flipped and still decodes",
                    e[0]
                );
            }
        }
    }

    #[test]
    fn every_bit_flip_with_other_data_around_the_entry() {
        // The same, with the entry inside a bigger image and `at` not 0.
        for e in all_samples().iter().filter(|e| e.len() < 200) {
            let mut image = vec![0u8; 24];
            image.extend_from_slice(e);
            image.extend_from_slice(&[0xA5; 40]);
            assert!(decode_entry(&image, 24).is_ok());
            for bit in 0..e.len() * 8 {
                let mut f = image.clone();
                f[24 + bit / 8] ^= 1 << (bit % 8);
                assert!(decode_entry(&f, 24).is_err(), "bit {bit}");
            }
        }
    }

    #[test]
    fn padding_is_not_covered_by_the_crc() {
        let mut image = OVF_ENTRY.to_vec();
        image.extend_from_slice(&[0; 16]);
        let mut dirty = image.clone();
        dirty[40] = 0xFF; // the first byte after the entry
        assert_eq!(decode_entry(&image, 0), decode_entry(&dirty, 0));
    }

    #[test]
    fn truncation_at_every_length() {
        for e in all_samples() {
            for n in 0..=e.len() {
                let r = decode_entry(&e[..n], 0);
                if n < ENTRY_HDR as usize {
                    assert_eq!(r, Ok(None), "kind {} cut to {n}", e[0]);
                } else if n < e.len() {
                    assert_eq!(r, Err(EntryError::TooShort), "kind {} cut to {n}", e[0]);
                } else {
                    assert!(matches!(r, Ok(Some(_))));
                }
            }
        }
        // `at` at every offset of a short image, valid or not.
        for e in all_samples().iter().filter(|e| e.len() < 100) {
            for at in 0..=e.len() as u32 + 3 {
                let _ = decode_entry(e, at);
            }
        }
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut rng = Rng(0xC0FFEE);
        for round in 0..20_000 {
            let n = rng.below(300) as usize;
            let mut img = vec![0u8; n];
            // A mix of zeros, small kinds and noise, so that the deeper checks run.
            for b in img.iter_mut() {
                *b = match rng.below(4) {
                    0 => 0,
                    1 => rng.below(8) as u8,
                    _ => rng.next() as u8,
                };
            }
            let at = match rng.below(4) {
                0 => 0,
                1 => rng.below(n as u64 + 2) as u32,
                2 => u32::MAX - rng.below(8) as u32,
                _ => rng.next() as u32,
            };
            if let Ok(Some((_, next))) = decode_entry(&img, at) {
                assert!(next > at, "round {round}: the walk would not advance");
            }
            for i in [
                0usize,
                1,
                2,
                usize::MAX,
                usize::MAX / 32 + 1,
                rng.next() as usize,
            ] {
                let _ = seg_entry_at(&img, i);
            }
            let _ = slot_words(&img).count();
        }
    }

    #[test]
    fn random_mutations_of_valid_entries_never_panic_and_never_read_past_the_image() {
        let samples = all_samples();
        let mut rng = Rng(7);
        for _ in 0..20_000 {
            let mut img = samples[rng.below(samples.len() as u64) as usize].clone();
            for _ in 0..1 + rng.below(4) {
                let i = rng.below(img.len() as u64) as usize;
                img[i] = rng.next() as u8;
            }
            if rng.below(2) == 0 {
                img.truncate(rng.below(img.len() as u64 + 1) as usize);
            }
            if let Ok(Some((e, next))) = decode_entry(&img, 0) {
                assert!(next as usize <= img.len());
                if let CkptEntry::SegTable { body, .. } = e {
                    for i in 0..body.len() / SEG_ENTRY_LEN {
                        let _ = seg_entry_at(body, i);
                    }
                }
            }
        }
    }

    #[test]
    fn slot_words_ignores_a_ragged_end() {
        assert_eq!(slot_words(&[]).count(), 0);
        assert_eq!(
            slot_words(&[1, 0, 0, 0, 0, 0, 0, 0, 9, 9]).collect::<Vec<_>>(),
            [1]
        );
    }

    #[test]
    fn review_decode_checks_every_table_row() {
        for (offset, bad, error) in [
            (4, 5, EntryError::BadValue),
            (5, 7, EntryError::BadValue),
            (6, 1, EntryError::BadReserved),
            (7, 1, EntryError::BadReserved),
        ] {
            let mut rows = SEGTAB_ENTRY[16..].to_vec();
            rows[32 + offset] = bad;
            let entry = with_crc(3, [0; 3], 64, 0, &rows);
            assert_eq!(seg_entry_at(&rows, 1), Err(error));
            assert_eq!(decode_entry(&entry, 0), Err(error));
        }
    }

    #[test]
    fn review_write_len_is_total_over_u32() {
        // A fill past the segment is clamped before it is rounded.
        for fill in [1_048_577, 4_000_000_000, u32::MAX - 4095, u32::MAX] {
            assert_eq!(write_len(fill), crate::consts::SEG_SIZE, "{fill}");
        }
    }

    #[test]
    fn review_entry_length_is_independent_of_prefix() {
        for at in 1..8 {
            let mut image = vec![0xff; at];
            image.extend_from_slice(&END_ENTRY);
            assert_eq!(
                decode_entry(&image, at as u32),
                Ok(Some((CkptEntry::End, image.len() as u32)))
            );
        }
    }
}
