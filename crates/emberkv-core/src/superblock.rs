//! Superblocks and the creation of a new store (`docs/formats.md` section 8):
//! encode, decode and pick a superblock, and the writes of `format`.

use emberkv_buf::AlignedBuf;
use emberkv_hash::crc32c;

use crate::api::{Action, IoBuf, IoId};
use crate::ckpt_format::ENTRY_HDR;
use crate::consts::{BLOCK, BUCKETS_PER_PAGE, MAX_SSD_SEGS, NONE_U32, SB_SIZE, SEG_HDR, SEG_SIZE};
use crate::record::RecordError;
use crate::types::{Lsn, SegId, Time};

// ---------------------------------------------------------------------------
// Layout (`docs/formats.md` section 8.1)
// ---------------------------------------------------------------------------

const SB_MAGIC_AT: usize = 0;
const SB_VER: usize = 8;
const SB_SHARD_ID: usize = 12;
const SB_NSHARDS: usize = 14;
const SB_STORE_ID: usize = 16;
const SB_HASH_SEED: usize = 32;
const SB_SEG_SIZE: usize = 40;
const SB_BLOCK: usize = 44;
const SB_SSD_SEGS: usize = 48;
const SB_NBUCKETS: usize = 52;
const SB_SEQ: usize = 56;
const SB_CLEAN: usize = 64;
/// First reserved range, up to `SB_CKPT_FIRST_SEG`.
const SB_RESERVED_1: usize = 65;
const SB_CKPT_FIRST_SEG: usize = 72;
const SB_D0_FIRST_SEG: usize = 76;
const SB_CKPT_LSN: usize = 80;
const SB_WALL_FLOOR: usize = 88;
const SB_EPOCH: usize = 92;
/// Second reserved range, up to `SB_CRC`.
const SB_RESERVED_2: usize = 96;
const SB_CRC: usize = 4092;
const SB_LEN: usize = SB_SIZE as usize;

/// Magic bytes of a superblock.
const SB_MAGIC: [u8; 8] = *b"EMBRKVSB";
/// Value of `ver` in every superblock.
const SB_VERSION: u32 = 1;
/// Value of `clean` after a clean stop.
const CLEAN_YES: u8 = 1;

const _: () = assert!(SB_CRC + 4 == SB_LEN);
// Superblocks are read and written as whole blocks.
const _: () = assert!(SB_SIZE.is_multiple_of(BLOCK as u64));

/// The fields of a superblock. `ckpt_first_seg` is `None` when the on-disk
/// value is `NONE_U32`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    pub shard_id: u16,
    pub nshards: u16,
    /// Random id of the store, drawn when it is created.
    pub store_id: [u8; 16],
    pub hash_seed: u64,
    /// Segments in the file.
    pub ssd_segs: u32,
    /// Size of the main index table.
    pub nbuckets: u32,
    /// Number of this superblock, one more at each write.
    pub sb_seq: u64,
    /// The last stop was a clean one.
    pub clean: bool,
    pub ckpt_first_seg: Option<SegId>,
    /// First D0 segment of the store.
    pub d0_first_seg: SegId,
    /// LSN mark of the latest checkpoint; 0 without one.
    pub ckpt_lsn: Lsn,
    /// Latest Unix second the store has seen.
    pub wall_floor: u32,
    /// Epoch of the latest open of the store.
    pub epoch: u32,
}

/// Encode `sb` into `out`; every byte is written. A `ckpt_first_seg` of
/// `Some(SegId(NONE_U32))` is a programmer error (panic).
pub fn encode_superblock(sb: &Superblock, out: &mut [u8; 4096]) {
    let ckpt_first_seg = match sb.ckpt_first_seg {
        Some(seg) => {
            assert!(
                seg.0 != NONE_U32,
                "ckpt_first_seg {} is the none marker",
                seg.0
            );
            seg.0
        }
        None => NONE_U32,
    };
    out.fill(0);
    put(out, SB_MAGIC_AT, SB_MAGIC);
    put(out, SB_VER, SB_VERSION.to_le_bytes());
    put(out, SB_SHARD_ID, sb.shard_id.to_le_bytes());
    put(out, SB_NSHARDS, sb.nshards.to_le_bytes());
    put(out, SB_STORE_ID, sb.store_id);
    put(out, SB_HASH_SEED, sb.hash_seed.to_le_bytes());
    put(out, SB_SEG_SIZE, SEG_SIZE.to_le_bytes());
    put(out, SB_BLOCK, BLOCK.to_le_bytes());
    put(out, SB_SSD_SEGS, sb.ssd_segs.to_le_bytes());
    put(out, SB_NBUCKETS, sb.nbuckets.to_le_bytes());
    put(out, SB_SEQ, sb.sb_seq.to_le_bytes());
    put(out, SB_CLEAN, [if sb.clean { CLEAN_YES } else { 0 }]);
    put(out, SB_CKPT_FIRST_SEG, ckpt_first_seg.to_le_bytes());
    put(out, SB_D0_FIRST_SEG, sb.d0_first_seg.0.to_le_bytes());
    put(out, SB_CKPT_LSN, sb.ckpt_lsn.to_le_bytes());
    put(out, SB_WALL_FLOOR, sb.wall_floor.to_le_bytes());
    put(out, SB_EPOCH, sb.epoch.to_le_bytes());
    let crc = crc32c(&out[..SB_CRC]);
    put(out, SB_CRC, crc.to_le_bytes());
}

/// Decode and check the superblock at the start of `buf`.
///
/// Checks, in order: shorter than 4096 bytes is `TooShort`; wrong magic is
/// `BadMagic`; `ver` not 1 is `BadVersion`; a reserved byte not 0 is
/// `BadReserved`; `seg_size` not `SEG_SIZE`, `block` not `BLOCK` or `ssd_segs`
/// above `MAX_SSD_SEGS` is `BadLimits`; a wrong CRC is `BadCrc`.
///
/// `clean` is true only for the byte 1: any other value opens the store by the
/// crash recovery path, which is always correct.
pub fn decode_superblock(buf: &[u8]) -> Result<Superblock, RecordError> {
    let Some(b) = buf.first_chunk::<SB_LEN>() else {
        return Err(RecordError::TooShort);
    };
    if get(b, SB_MAGIC_AT) != SB_MAGIC {
        return Err(RecordError::BadMagic);
    }
    if u32::from_le_bytes(get(b, SB_VER)) != SB_VERSION {
        return Err(RecordError::BadVersion);
    }
    let mut reserved = b[SB_RESERVED_1..SB_CKPT_FIRST_SEG]
        .iter()
        .chain(&b[SB_RESERVED_2..SB_CRC]);
    if reserved.any(|&byte| byte != 0) {
        return Err(RecordError::BadReserved);
    }
    let ssd_segs = u32::from_le_bytes(get(b, SB_SSD_SEGS));
    if u32::from_le_bytes(get(b, SB_SEG_SIZE)) != SEG_SIZE
        || u32::from_le_bytes(get(b, SB_BLOCK)) != BLOCK
        || ssd_segs > MAX_SSD_SEGS
    {
        return Err(RecordError::BadLimits);
    }
    if u32::from_le_bytes(get(b, SB_CRC)) != crc32c(&b[..SB_CRC]) {
        return Err(RecordError::BadCrc);
    }
    let ckpt_first_seg = u32::from_le_bytes(get(b, SB_CKPT_FIRST_SEG));
    Ok(Superblock {
        shard_id: u16::from_le_bytes(get(b, SB_SHARD_ID)),
        nshards: u16::from_le_bytes(get(b, SB_NSHARDS)),
        store_id: get(b, SB_STORE_ID),
        hash_seed: u64::from_le_bytes(get(b, SB_HASH_SEED)),
        ssd_segs,
        nbuckets: u32::from_le_bytes(get(b, SB_NBUCKETS)),
        sb_seq: u64::from_le_bytes(get(b, SB_SEQ)),
        clean: b[SB_CLEAN] == CLEAN_YES,
        ckpt_first_seg: (ckpt_first_seg != NONE_U32).then_some(SegId(ckpt_first_seg)),
        d0_first_seg: SegId(u32::from_le_bytes(get(b, SB_D0_FIRST_SEG))),
        ckpt_lsn: u64::from_le_bytes(get(b, SB_CKPT_LSN)),
        wall_floor: u32::from_le_bytes(get(b, SB_WALL_FLOOR)),
        epoch: u32::from_le_bytes(get(b, SB_EPOCH)),
    })
}

/// Decode the superblock at `offset` (`0` for copy A, `SB_SIZE` for copy B) and
/// verify its slot parity (`docs/formats.md` section 8.1: `sb_seq >= 1`, odd at
/// copy A, even at copy B). A copy in the wrong place or with `sb_seq == 0` is
/// `BadLimits`.
pub fn decode_superblock_at(buf: &[u8], offset: u64) -> Result<Superblock, RecordError> {
    let sb = decode_superblock(buf)?;
    if sb.sb_seq == 0 || superblock_offset(sb.sb_seq) != offset {
        return Err(RecordError::BadLimits);
    }
    Ok(sb)
}

/// The valid superblock with the highest `sb_seq` among the two copies; `None`
/// when neither is valid.
pub fn pick_superblock(a: &[u8], b: &[u8]) -> Option<Superblock> {
    match (decode_superblock(a).ok(), decode_superblock(b).ok()) {
        (Some(a), Some(b)) => Some(if b.sb_seq > a.sb_seq { b } else { a }),
        (a, b) => a.or(b),
    }
}

/// Like [`pick_superblock`], but also requires each copy to be in its own slot
/// (odd `sb_seq >= 1` at copy A / offset 0, even `sb_seq >= 2` at copy B /
/// `SB_SIZE`). A copy in the wrong place is treated as invalid (`docs/formats.md`
/// section 8.1).
pub fn pick_superblock_in_place(a: &[u8], b: &[u8]) -> Option<Superblock> {
    match (
        decode_superblock_at(a, 0).ok(),
        decode_superblock_at(b, SB_SIZE).ok(),
    ) {
        (Some(a), Some(b)) => Some(if b.sb_seq > a.sb_seq { b } else { a }),
        (a, b) => a.or(b),
    }
}

/// Main index pages one CKPT segment holds: a page is one block behind its
/// entry header, and an entry does not cross segments (`docs/formats.md`
/// sections 9.1 and 9.2).
const CKPT_PAGES_PER_SEG: u32 = (SEG_SIZE - SEG_HDR) / (BLOCK + ENTRY_HDR);

/// CKPT segments the main index table of `nbuckets` buckets needs.
pub(crate) fn ckpt_main_segs(nbuckets: u32) -> u32 {
    nbuckets
        .div_ceil(BUCKETS_PER_PAGE as u32)
        .div_ceil(CKPT_PAGES_PER_SEG)
}

/// The largest `nbuckets` of a store of `ssd_segs` segments: the most whose
/// main index pages fit in that many CKPT segments, at most `u32::MAX` (D-40).
///
/// It is there so that a superblock cannot ask for an absurd index allocation:
/// the main table is never larger than the segment area of the file. It is not
/// a bound on the keys of the SSD, as the index also holds keys that are only
/// in RAM. A store above it can never complete a checkpoint.
pub fn max_nbuckets(ssd_segs: u32) -> u32 {
    let buckets = u64::from(ssd_segs) * u64::from(CKPT_PAGES_PER_SEG) * BUCKETS_PER_PAGE as u64;
    u32::try_from(buckets).unwrap_or(u32::MAX)
}

/// File offset of the superblock numbered `sb_seq`: odd numbers go to copy A,
/// even numbers to copy B.
pub fn superblock_offset(sb_seq: u64) -> u64 {
    if sb_seq.is_multiple_of(2) {
        SB_SIZE
    } else {
        0
    }
}

/// Copy the bytes of a field into the superblock. `at` is a layout constant, in bounds.
fn put<const N: usize>(b: &mut [u8; SB_LEN], at: usize, bytes: [u8; N]) {
    b[at..at + N].copy_from_slice(&bytes);
}

/// The bytes of a field. `at` is a layout constant, in bounds.
fn get<const N: usize>(b: &[u8; SB_LEN], at: usize) -> [u8; N] {
    let mut bytes = [0; N];
    bytes.copy_from_slice(&b[at..at + N]);
    bytes
}

// ---------------------------------------------------------------------------
// Creating a store
// ---------------------------------------------------------------------------

/// What `format` needs to know about the shard file to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatConfig {
    pub shard_id: u16,
    pub nshards: u16,
    pub ssd_segs: u32,
    pub nbuckets: u32,
}

/// `sb_seq` of the last copy `format` writes. Numbers start at 1.
const FORMAT_COPIES: u64 = 2;

/// Emit the actions that write a new store: superblock A (`sb_seq` 1), copy B
/// (`sb_seq` 2), then `Sync`. `ssd_segs` above `MAX_SSD_SEGS` gives a single
/// `Fatal`.
///
/// Nothing is written to the segment area, which must be all zero: the file has
/// just been created. The header of the first D0 segment goes to disk with the
/// first commit.
///
/// This is not a state machine: the caller carries out the actions one by one
/// and waits for each, so the `Sync` is submitted only once both writes completed.
pub fn format(
    cfg: &FormatConfig,
    store_id: [u8; 16],
    hash_seed: u64,
    now: Time,
    out: &mut Vec<Action>,
) {
    if cfg.ssd_segs == 0 || cfg.ssd_segs > MAX_SSD_SEGS {
        out.push(Action::Fatal {
            reason: format!(
                "format: ssd_segs {} outside 1..={MAX_SSD_SEGS}",
                cfg.ssd_segs
            ),
        });
        return;
    }
    let max_buckets = max_nbuckets(cfg.ssd_segs);
    if cfg.nbuckets == 0 || cfg.nbuckets > max_buckets {
        out.push(Action::Fatal {
            reason: format!(
                "format: nbuckets {} outside 1..={max_buckets} for {} SSD segments",
                cfg.nbuckets, cfg.ssd_segs
            ),
        });
        return;
    }
    for sb_seq in 1..=FORMAT_COPIES {
        let sb = Superblock {
            shard_id: cfg.shard_id,
            nshards: cfg.nshards,
            store_id,
            hash_seed,
            ssd_segs: cfg.ssd_segs,
            nbuckets: cfg.nbuckets,
            sb_seq,
            clean: false,
            ckpt_first_seg: None,
            d0_first_seg: SegId(0),
            ckpt_lsn: 0,
            wall_floor: now.wall_s,
            epoch: 0,
        };
        let mut bytes = [0; SB_LEN];
        encode_superblock(&sb, &mut bytes);
        let Some(mut buf) = AlignedBuf::zeroed(SB_LEN) else {
            // SB_SIZE is a multiple of ALIGN, checked at the top of this file.
            unreachable!("SB_SIZE is a valid buffer length");
        };
        buf.as_mut_slice().copy_from_slice(&bytes);
        out.push(Action::Write {
            io: IoId(sb_seq),
            offset: superblock_offset(sb_seq),
            buf: IoBuf::Owned(buf),
        });
    }
    out.push(Action::Sync {
        io: IoId(FORMAT_COPIES + 1),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SegId;

    /// CRC of `fixed_bytes`, computed outside this crate.
    const FIXED_CRC: u32 = 0xCCD8_ABB9;
    /// Same bytes with `ckpt_first_seg` = `NONE_U32` and `clean` = 0.
    const FIXED_CRC_NO_CKPT: u32 = 0x04F3_4F9F;

    const NOW: Time = Time {
        mono_ns: 77_000_000_000,
        wall_s: 1_700_000_123,
    };

    fn sample() -> Superblock {
        Superblock {
            shard_id: 0x0102,
            nshards: 0x0304,
            store_id: [
                0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C, 0x1D,
                0x1E, 0x1F,
            ],
            hash_seed: 0x1122_3344_5566_7788,
            ssd_segs: 0x0001_2345,
            nbuckets: 0x0A0B_0C0D,
            sb_seq: 0x0102_0304_0506_0708,
            clean: true,
            ckpt_first_seg: Some(SegId(0x2122_2324)),
            d0_first_seg: SegId(0x3132_3334),
            ckpt_lsn: 0x4142_4344_4546_4748,
            wall_floor: 0x5152_5354,
            epoch: 0x6162_6364,
        }
    }

    /// `sample()` laid out by hand from the table of `docs/formats.md` section 8.1.
    fn fixed_bytes() -> [u8; 4096] {
        let mut b = [0u8; 4096];
        b[0..8].copy_from_slice(b"EMBRKVSB");
        b[8..12].copy_from_slice(&[1, 0, 0, 0]);
        b[12..14].copy_from_slice(&[0x02, 0x01]);
        b[14..16].copy_from_slice(&[0x04, 0x03]);
        for (i, byte) in b[16..32].iter_mut().enumerate() {
            *byte = 0x10 + i as u8;
        }
        b[32..40].copy_from_slice(&[0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]);
        b[40..44].copy_from_slice(&[0, 0, 0x10, 0]);
        b[44..48].copy_from_slice(&[0, 0x10, 0, 0]);
        b[48..52].copy_from_slice(&[0x45, 0x23, 0x01, 0x00]);
        b[52..56].copy_from_slice(&[0x0D, 0x0C, 0x0B, 0x0A]);
        b[56..64].copy_from_slice(&[8, 7, 6, 5, 4, 3, 2, 1]);
        b[64] = 1;
        b[72..76].copy_from_slice(&[0x24, 0x23, 0x22, 0x21]);
        b[76..80].copy_from_slice(&[0x34, 0x33, 0x32, 0x31]);
        b[80..88].copy_from_slice(&[0x48, 0x47, 0x46, 0x45, 0x44, 0x43, 0x42, 0x41]);
        b[88..92].copy_from_slice(&[0x54, 0x53, 0x52, 0x51]);
        b[92..96].copy_from_slice(&[0x64, 0x63, 0x62, 0x61]);
        b[4092..].copy_from_slice(&FIXED_CRC.to_le_bytes());
        b
    }

    fn encoded(sb: &Superblock) -> [u8; 4096] {
        // Dirty, so a byte left unwritten shows.
        let mut out = [0xEE; 4096];
        encode_superblock(sb, &mut out);
        out
    }

    fn fix_crc(b: &mut [u8; 4096]) {
        let crc = crc32c(&b[..4092]);
        b[4092..].copy_from_slice(&crc.to_le_bytes());
    }

    // Acceptance 1.
    #[test]
    fn superblock_roundtrips_and_matches_the_fixed_bytes() {
        let sb = sample();
        assert_eq!(encoded(&sb), fixed_bytes());
        assert_eq!(decode_superblock(&fixed_bytes()), Ok(sb.clone()));

        let bare = Superblock {
            clean: false,
            ckpt_first_seg: None,
            ..sb
        };
        let mut bytes = fixed_bytes();
        bytes[64] = 0;
        bytes[72..76].fill(0xFF);
        bytes[4092..].copy_from_slice(&FIXED_CRC_NO_CKPT.to_le_bytes());
        assert_eq!(encoded(&bare), bytes);
        assert_eq!(decode_superblock(&bytes), Ok(bare));
    }

    #[test]
    fn decode_ignores_bytes_past_the_superblock() {
        let mut long = fixed_bytes().to_vec();
        long.extend_from_slice(&[0xAB; 100]);
        assert_eq!(decode_superblock(&long), Ok(sample()));
    }

    // Acceptance 1 and the error list of the contract: each defect, with the CRC
    // made right again, so the named check is what finds it.
    #[test]
    fn decode_names_the_defect() {
        let with = |at: usize, bytes: &[u8]| {
            let mut b = fixed_bytes();
            b[at..at + bytes.len()].copy_from_slice(bytes);
            fix_crc(&mut b);
            decode_superblock(&b)
        };
        for at in 0..8 {
            assert_eq!(with(at, b"?"), Err(RecordError::BadMagic), "magic {at}");
        }
        for ver in [0u32, 2, 0x0100_0001] {
            assert_eq!(with(8, &ver.to_le_bytes()), Err(RecordError::BadVersion));
        }
        for at in [65, 71, 96, 97, 2000, 4091] {
            assert_eq!(with(at, &[1]), Err(RecordError::BadReserved), "byte {at}");
        }
        for seg_size in [SEG_SIZE - 1, SEG_SIZE * 2, 0] {
            let got = with(40, &seg_size.to_le_bytes());
            assert_eq!(got, Err(RecordError::BadLimits));
        }
        for block in [512u32, 8192, 0] {
            assert_eq!(with(44, &block.to_le_bytes()), Err(RecordError::BadLimits));
        }
        let over = with(48, &(MAX_SSD_SEGS + 1).to_le_bytes());
        assert_eq!(over, Err(RecordError::BadLimits));
        let most = with(48, &MAX_SSD_SEGS.to_le_bytes()).expect("the limit itself is valid");
        assert_eq!(most.ssd_segs, MAX_SSD_SEGS);

        assert_eq!(decode_superblock(&[]), Err(RecordError::TooShort));
        let short = &fixed_bytes()[..4095];
        assert_eq!(decode_superblock(short), Err(RecordError::TooShort));
        assert_eq!(decode_superblock(&[0; 4096]), Err(RecordError::BadMagic));
    }

    #[test]
    fn any_other_flipped_bit_is_a_bad_crc() {
        for at in (12..40).chain(52..65).chain(72..96).chain(4092..4096) {
            let mut b = fixed_bytes();
            b[at] ^= 0x10;
            assert_eq!(decode_superblock(&b), Err(RecordError::BadCrc), "byte {at}");
        }
    }

    #[test]
    fn only_clean_equal_to_one_means_a_clean_stop() {
        for (byte, clean) in [(0u8, false), (1, true), (2, false), (0xFF, false)] {
            let mut b = fixed_bytes();
            b[64] = byte;
            fix_crc(&mut b);
            assert_eq!(decode_superblock(&b).map(|sb| sb.clean), Ok(clean));
        }
    }

    #[test]
    #[should_panic(expected = "ckpt_first_seg")]
    fn encoding_the_none_marker_as_a_segment_is_a_programmer_error() {
        let sb = Superblock {
            ckpt_first_seg: Some(SegId(NONE_U32)),
            ..sample()
        };
        encoded(&sb);
    }

    // Acceptance 2.
    #[test]
    fn pick_takes_the_valid_copy_with_the_highest_sb_seq() {
        let with_seq = |sb_seq| Superblock { sb_seq, ..sample() };
        let (old, new) = (encoded(&with_seq(7)), encoded(&with_seq(8)));
        assert_eq!(pick_superblock(&old, &new), Some(with_seq(8)));
        assert_eq!(pick_superblock(&new, &old), Some(with_seq(8)));

        let mut bad = new;
        bad[100] = 1;
        assert_eq!(pick_superblock(&old, &bad), Some(with_seq(7)));
        assert_eq!(pick_superblock(&bad, &old), Some(with_seq(7)));
        assert_eq!(pick_superblock(&bad, &bad), None);
        assert_eq!(pick_superblock(&[], &[0; 4096]), None);
    }

    // Acceptance 3.
    #[test]
    fn odd_sb_seq_goes_to_copy_a_and_even_to_copy_b() {
        assert_eq!(superblock_offset(1), 0);
        assert_eq!(superblock_offset(2), 4096);
        assert_eq!(superblock_offset(3), 0);
        assert_eq!(superblock_offset(u64::MAX - 1), 4096);
    }

    // Acceptance 5, the actions; what they leave on a disk is tested in emberkv-sim.
    #[test]
    fn format_emits_two_writes_then_one_sync() {
        let cfg = FormatConfig {
            shard_id: 3,
            nshards: 4,
            ssd_segs: MAX_SSD_SEGS,
            nbuckets: 99,
        };
        let mut out = Vec::new();
        format(&cfg, [9; 16], 0xABCD, NOW, &mut out);
        let want = |sb_seq| Superblock {
            shard_id: 3,
            nshards: 4,
            store_id: [9; 16],
            hash_seed: 0xABCD,
            ssd_segs: MAX_SSD_SEGS,
            nbuckets: 99,
            sb_seq,
            clean: false,
            ckpt_first_seg: None,
            d0_first_seg: SegId(0),
            ckpt_lsn: 0,
            wall_floor: NOW.wall_s,
            epoch: 0,
        };
        assert_eq!(out.len(), 3);
        for (i, (action, at)) in out.iter().zip([0, 4096]).enumerate() {
            let Action::Write { io, offset, buf } = action else {
                panic!("action {i} is {action:?}");
            };
            let seq = i as u64 + 1;
            assert_eq!((*io, *offset), (IoId(seq), at));
            let IoBuf::Owned(buf) = buf else {
                panic!("write {i} does not own its buffer");
            };
            assert_eq!(buf.len(), 4096);
            assert_eq!(decode_superblock(buf.as_slice()), Ok(want(seq)));
        }
        assert!(matches!(out[2], Action::Sync { io: IoId(3) }));
    }

    // Acceptance 8.
    #[test]
    fn format_refuses_too_many_segments() {
        let cfg = FormatConfig {
            shard_id: 0,
            nshards: 1,
            ssd_segs: MAX_SSD_SEGS + 1,
            nbuckets: 1,
        };
        let mut out = Vec::new();
        format(&cfg, [0; 16], 0, NOW, &mut out);
        assert_eq!(out.len(), 1);
        let Action::Fatal { reason } = &out[0] else {
            panic!("got {:?}", out[0]);
        };
        assert!(reason.contains("ssd_segs"), "{reason}");
    }

    #[test]
    fn decode_at_and_pick_in_place_enforce_slot_parity_and_healthy_states() {
        let with_seq = |sb_seq| Superblock { sb_seq, ..sample() };
        // Right after format: copy A has sb_seq 1, copy B has sb_seq 2.
        let (a1, b2) = (encoded(&with_seq(1)), encoded(&with_seq(2)));
        assert_eq!(decode_superblock_at(&a1, 0), Ok(with_seq(1)));
        assert_eq!(decode_superblock_at(&b2, SB_SIZE), Ok(with_seq(2)));
        assert_eq!(pick_superblock_in_place(&a1, &b2), Some(with_seq(2)));

        // Swapped copies: both are in the wrong slot and rejected.
        assert_eq!(decode_superblock_at(&b2, 0), Err(RecordError::BadLimits));
        assert_eq!(
            decode_superblock_at(&a1, SB_SIZE),
            Err(RecordError::BadLimits)
        );
        assert_eq!(pick_superblock_in_place(&b2, &a1), None);

        // sb_seq = 0 is never valid in either slot.
        let z = encoded(&with_seq(0));
        assert_eq!(decode_superblock_at(&z, 0), Err(RecordError::BadLimits));
        assert_eq!(
            decode_superblock_at(&z, SB_SIZE),
            Err(RecordError::BadLimits)
        );

        // Torn superblock write: whichever copy is undamaged in its own slot wins.
        let mut torn = b2;
        torn[100] = 1;
        assert_eq!(pick_superblock_in_place(&a1, &torn), Some(with_seq(1)));
        assert_eq!(pick_superblock_in_place(&torn, &b2), Some(with_seq(2)));

        // One valid copy and one wrong-slot copy: only the in-place copy counts.
        let odd_newer = encoded(&with_seq(5));
        assert_eq!(pick_superblock_in_place(&a1, &odd_newer), Some(with_seq(1)));
    }

    #[test]
    fn max_nbuckets_and_format_bound_index_size_from_file_size() {
        assert_eq!(max_nbuckets(0), 0);
        // 254 pages of 64 buckets in each segment.
        assert_eq!(max_nbuckets(1), 16_256);
        assert_eq!(max_nbuckets(64), 64 * 16_256);
        for segs in [1, 2, 64, 4096] {
            assert_eq!(ckpt_main_segs(max_nbuckets(segs)), segs);
            assert_eq!(ckpt_main_segs(max_nbuckets(segs) + 1), segs + 1);
        }
        assert!(max_nbuckets(264_208) < u32::MAX);
        assert_eq!(max_nbuckets(MAX_SSD_SEGS), u32::MAX);
        // `--shard-gb 0.0625 --max-keys 1750000`: healthy, RAM holds the keys
        // that the SSD cannot.
        assert!(max_nbuckets(64) >= 250_000);

        // format accepts nbuckets == max_nbuckets(ssd_segs) and refuses above it or 0.
        let ok_cfg = FormatConfig {
            shard_id: 0,
            nshards: 1,
            ssd_segs: 64,
            nbuckets: max_nbuckets(64),
        };
        let mut out = Vec::new();
        format(&ok_cfg, [1; 16], 0, NOW, &mut out);
        assert_eq!(out.len(), 3);

        for bad_nbuckets in [0, max_nbuckets(64) + 1] {
            let mut out = Vec::new();
            format(
                &FormatConfig {
                    nbuckets: bad_nbuckets,
                    ..ok_cfg
                },
                [1; 16],
                0,
                NOW,
                &mut out,
            );
            assert_eq!(out.len(), 1);
            assert!(matches!(out[0], Action::Fatal { .. }), "{bad_nbuckets}");
        }
    }
}
