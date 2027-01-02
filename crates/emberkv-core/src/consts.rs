//! Every constant of `docs/formats.md` section 1, declared once.
//!
//! Two exceptions live in the bottom crates because of the dependency direction:
//! `ALIGN` in `emberkv-buf` (`BLOCK` is defined from it) and `KEY_MIN`, `KEY_MAX`,
//! `VAL_MAX` in `emberkv-hash` (re-exported here).
//!
//! Types follow where each constant is used: lengths and offsets inside a segment
//! are `u32`, offsets in the shard file are `u64`, segment counts are `u32`, and
//! sizes of in-memory arrays are `usize`.

pub use emberkv_hash::{KEY_MAX, KEY_MIN, VAL_MAX};

/// Unit of SSD reads and writes. Equal to `ALIGN`.
pub const BLOCK: u32 = emberkv_buf::ALIGN as u32;
/// Size of one segment (1 MiB).
pub const SEG_SIZE: u32 = 1_048_576;
/// Size of the segment header.
pub const SEG_HDR: u32 = 64;
/// Size of the record header.
pub const REC_HDR: u32 = 32;
/// Records start and end at a multiple of this.
pub const REC_ALIGN: u32 = 8;

/// Bits of the segment id in an address.
pub const SEG_ID_BITS: u32 = 23;
/// Bits of the in-segment position in an address, in units of `REC_ALIGN` bytes.
pub const OFF_BITS: u32 = 17;
/// Segment ids from here up live only in RAM.
pub const RAM_SEG_BASE: u32 = 4_194_304;
/// Most SSD segments of one shard. `format` rejects a larger `ssd_segs`.
pub const MAX_SSD_SEGS: u32 = 4_194_304;

/// Data slots in one bucket.
pub const SLOTS_PER_BUCKET: usize = 7;
/// Size of one bucket.
pub const BUCKET_SIZE: usize = 64;
/// Buckets in one 4096-byte index page.
pub const BUCKETS_PER_PAGE: usize = 64;
/// Largest value of the read counter of a slot.
pub const FREQ_MAX: u8 = 3;

/// Size of one superblock.
pub const SB_SIZE: u64 = 4096;
/// File offset of segment 0.
pub const SEG_BASE: u64 = 1_048_576;

/// Least remaining lifetime (seconds) for a cache record to go down to SSD.
pub const MIN_SSD_TTL: u32 = 600;
/// Percentage of RAM segments reserved for the new area.
pub const NEW_AREA_PCT: u32 = 10;
/// Slots of the "recently evicted" filter.
pub const GHOST_SLOTS: u32 = 1_048_576;
/// D0 bytes written since the last checkpoint that make a checkpoint due.
pub const CKPT_D0_BYTES: u64 = 2_147_483_648;
/// Longest gap (seconds) between two checkpoints while D0 has changes.
pub const CKPT_MAX_INTERVAL_S: u32 = 600;
/// Largest percentage of a cache segment kept when it is evicted.
pub const REINSERT_MAX_PCT: u32 = 25;
/// Most records each background job handles in one tick.
pub const TICK_BUDGET: u32 = 256;

/// Smallest `ram_segs` of a RAM-only shard.
pub const RAM_SEGS_MIN: u32 = 8;
/// Smallest `ram_segs` of a shard with SSD.
pub const RAM_SEGS_MIN_SSD: u32 = 32;
/// Free RAM segments below which eviction from RAM runs.
pub const RAM_FREE_MIN: u32 = 4;
/// RAM segments left out of the fit budget for live records: the free ones
/// eviction keeps and the two open ones (D-43, D-44).
pub const RAM_FIT_SPARE_SEGS: u32 = RAM_FREE_MIN + 2;
/// Fit limit as a percentage of the RAM available for live records: while
/// within it, eviction compacts live cache records instead of dropping them
/// (D-43, D-44).
pub const RAM_FIT_PCT: u32 = 85;
/// Most concurrent verification reads while replaying D0.
pub const REPLAY_READS_MAX: usize = 256;
/// Most checkpoint index pages copied per tick.
pub const CKPT_PAGES_PER_TICK: u32 = 64;
/// Most overflow slots in one type-2 checkpoint entry.
pub const CKPT_OVF_SLOTS_MAX: u32 = 8192;
/// Most segments in one type-3 checkpoint entry.
pub const CKPT_SEGTAB_MAX: u32 = 1024;

/// Reserve for D1 and D2 above the checkpoint threshold.
pub const RESERVE_CLEAN_SEGS: u32 = 4;
/// Reserve for delete records above the cleaner threshold.
pub const RESERVE_DELETE_SEGS: u32 = 2;
/// Gap between the threshold accepting durable DELETE and the one accepting durable PUT.
pub const RESERVE_PUT_SEGS: u32 = 2;
/// Segments kept for durable PUTs above the level at which they are refused; the
/// cache streams stop there (D-28).
pub const RESERVE_CACHE_SEGS: u32 = 4;
/// Fixed part of `LOW_WATER`.
pub const LOW_WATER_MIN_SEGS: u32 = 16;
/// Proportional part of `LOW_WATER` (percent of the SSD segments, rounded down).
pub const LOW_WATER_PCT: u32 = 6;
/// Eviction of cache segments stops once the free count exceeds `LOW_WATER` plus this.
pub const LOW_WATER_SLACK: u32 = 8;
/// A checkpoint for lack of space is considered once the free count is at most
/// `RESERVE_PUT` plus the margin divided by this.
pub const CKPT_FREE_DIV: u32 = 4;
/// Such a checkpoint then runs if at least the margin divided by this many
/// segments are `PendingFree`.
pub const CKPT_YIELD_DIV: u32 = 2;
/// Once the free count is at most `RESERVE_PUT`, a checkpoint runs if at least
/// the margin divided by this many segments are `PendingFree`.
pub const CKPT_URGENT_DIV: u32 = 4;
/// Garbage percentage of the durable group above which the cleaner runs while
/// cache segments are being evicted.
pub const DURABLE_GARBAGE_PCT: u32 = 33;

/// Most durable writes that wait for a free SSD segment at once (D-42); one
/// more is not made to wait.
pub const SPACE_WAIT_MAX: usize = 4096;
/// Checkpoints in a row that free nothing more, after which writes waiting for
/// space are refused (D-42).
pub const SPACE_WAIT_CKPTS_MAX: u32 = 4;
/// Most unanswered requests of one connection.
pub const CONN_PENDING_MAX: usize = 1024;
/// `WakeAt` interval while background work is unfinished.
pub const TICK_WAKE_NS: u64 = 1_000_000;
/// "None" for a u32 field.
pub const NONE_U32: u32 = 0xFFFF_FFFF;

// Relations the table states in words; a wrong edit above fails the build.
const _: () = assert!(BLOCK as usize == emberkv_buf::ALIGN);
const _: () = assert!(RAM_SEG_BASE == 1 << (SEG_ID_BITS - 1));
const _: () = assert!(MAX_SSD_SEGS <= RAM_SEG_BASE);
const _: () = assert!((REC_ALIGN << OFF_BITS) == SEG_SIZE);
const _: () = assert!(SEG_SIZE.is_multiple_of(BLOCK));
const _: () = assert!(BUCKET_SIZE * BUCKETS_PER_PAGE == BLOCK as usize);
const _: () = assert!(SEG_BASE >= 2 * SB_SIZE);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_formats_constant_has_its_value() {
        assert_eq!(BLOCK, 4096);
        assert_eq!(BLOCK, emberkv_buf::ALIGN as u32);
        assert_eq!(SEG_SIZE, 1_048_576);
        assert_eq!(SEG_HDR, 64);
        assert_eq!(REC_HDR, 32);
        assert_eq!(REC_ALIGN, 8);
        assert_eq!(KEY_MIN, 1);
        assert_eq!(KEY_MAX, 255);
        assert_eq!(VAL_MAX, 8192);
        assert_eq!(SEG_ID_BITS, 23);
        assert_eq!(OFF_BITS, 17);
        assert_eq!(RAM_SEG_BASE, 4_194_304);
        assert_eq!(RAM_SEG_BASE, 1 << 22);
        assert_eq!(MAX_SSD_SEGS, 4_194_304);
        assert_eq!(MAX_SSD_SEGS, 1 << 22);
        assert_eq!(SLOTS_PER_BUCKET, 7);
        assert_eq!(BUCKET_SIZE, 64);
        assert_eq!(BUCKETS_PER_PAGE, 64);
        assert_eq!(FREQ_MAX, 3);
        assert_eq!(SB_SIZE, 4096);
        assert_eq!(SEG_BASE, 1_048_576);
        assert_eq!(MIN_SSD_TTL, 600);
        assert_eq!(NEW_AREA_PCT, 10);
        assert_eq!(GHOST_SLOTS, 1_048_576);
        assert_eq!(CKPT_D0_BYTES, 2_147_483_648);
        assert_eq!(CKPT_MAX_INTERVAL_S, 600);
        assert_eq!(REINSERT_MAX_PCT, 25);
        assert_eq!(TICK_BUDGET, 256);
        assert_eq!(RAM_SEGS_MIN, 8);
        assert_eq!(RAM_SEGS_MIN_SSD, 32);
        assert_eq!(RAM_FREE_MIN, 4);
        assert_eq!(RAM_FIT_SPARE_SEGS, 6);
        assert_eq!(RAM_FIT_PCT, 85);
        assert_eq!(REPLAY_READS_MAX, 256);
        assert_eq!(CKPT_PAGES_PER_TICK, 64);
        assert_eq!(CKPT_OVF_SLOTS_MAX, 8192);
        assert_eq!(CKPT_SEGTAB_MAX, 1024);
        assert_eq!(RESERVE_CLEAN_SEGS, 4);
        assert_eq!(RESERVE_DELETE_SEGS, 2);
        assert_eq!(RESERVE_PUT_SEGS, 2);
        assert_eq!(RESERVE_CACHE_SEGS, 4);
        assert_eq!(LOW_WATER_MIN_SEGS, 16);
        assert_eq!(LOW_WATER_PCT, 6);
        assert_eq!(LOW_WATER_SLACK, 8);
        assert_eq!(CKPT_FREE_DIV, 4);
        assert_eq!(CKPT_YIELD_DIV, 2);
        assert_eq!(CKPT_URGENT_DIV, 4);
        assert_eq!(DURABLE_GARBAGE_PCT, 33);
        assert_eq!(CONN_PENDING_MAX, 1024);
        assert_eq!(SPACE_WAIT_MAX, 4096);
        assert_eq!(SPACE_WAIT_CKPTS_MAX, 4);
        assert_eq!(TICK_WAKE_NS, 1_000_000);
        assert_eq!(NONE_U32, 0xFFFF_FFFF);
    }

    #[test]
    fn length_limits_are_the_hash_crate_ones() {
        assert_eq!(KEY_MIN, emberkv_hash::KEY_MIN);
        assert_eq!(KEY_MAX, emberkv_hash::KEY_MAX);
        assert_eq!(VAL_MAX, emberkv_hash::VAL_MAX);
    }
}
