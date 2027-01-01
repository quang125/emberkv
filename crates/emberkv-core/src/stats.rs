//! Shard counters (`docs/architecture.md` section 19).
//!
//! The fields are declared once, in table order, by `stats_fields!`; the same
//! list gives the `name=value` lines of the STATS reply, so a field name and
//! its line name cannot drift apart. Later stages insert their fields at the
//! place the table gives them.

use std::fmt::Write as _;

/// Declares `Stats` with one `pub u64` field per name and `Stats::fields`,
/// which lists `(name, value)` in declaration order.
macro_rules! stats_fields {
    ($($(#[doc = $doc:literal])* $name:ident,)*) => {
        /// The counters of one shard. Every field is a `u64`; the STATS reply
        /// lists them in declaration order, which is the order of the table
        /// in `docs/architecture.md` section 19.
        #[derive(Debug, Clone, PartialEq, Eq, Default)]
        pub struct Stats {
            $($(#[doc = $doc])* pub $name: u64,)*
        }

        impl Stats {
            /// Every counter as `(name, value)`, in table order.
            pub fn fields(&self) -> Vec<(&'static str, u64)> {
                vec![$((stringify!($name), self.$name),)*]
            }
        }
    };
}

stats_fields! {
    /// GET commands of the cache group.
    get_cache,
    /// GET commands of the durable group.
    get_durable,
    /// PUT commands of the cache group that were accepted.
    put_cache,
    /// PUT commands of the durable group that were accepted: their record is
    /// in the D0 log.
    put_durable,
    /// DELETE commands of the cache group that were accepted.
    delete_cache,
    /// DELETE commands of the durable group that were accepted.
    delete_durable,
    /// Cache GETs answered with a value from RAM.
    hit_ram_cache,
    /// Durable GETs answered with a value from RAM.
    hit_ram_durable,
    /// Cache GETs answered with a value after a read of the SSD.
    hit_ssd_cache,
    /// Durable GETs answered with a value after a read of the SSD.
    hit_ssd_durable,
    /// Cache GETs answered with `NOT_FOUND`.
    miss_cache,
    /// Durable GETs answered with `NOT_FOUND`.
    miss_durable,
    /// Key plus value bytes of the accepted cache PUTs.
    client_bytes_cache,
    /// Key plus value bytes of the accepted durable PUTs.
    client_bytes_durable,
    /// Bytes submitted for writing to D0, headers and padding included.
    ssd_bytes_d0,
    /// Bytes submitted for writing to D1, headers and padding included.
    ssd_bytes_d1,
    /// Bytes submitted for writing to D2, headers and padding included.
    ssd_bytes_d2,
    /// Bytes submitted for writing to the cache streams, padding included.
    ssd_bytes_c,
    /// Bytes submitted for writing for checkpoints and superblocks.
    ssd_bytes_ckpt,
    /// SSD segments opened.
    segs_opened,
    /// SSD segments given back.
    segs_freed,
    /// Current value: free SSD segments.
    segs_free,
    /// Current value: RAM segments in use.
    ram_segs_used,
    /// Durable commands refused with `ERR_FULL` for lack of SSD segments.
    full_ssd,
    /// Current value: `PendingFree` segments.
    segs_pending,
    /// Cache records that left RAM because they were cold.
    ram_drop_cold,
    /// Cache records that left RAM because they had expired.
    ram_drop_expired,
    /// Cache records that left RAM because remaining TTL was below `MIN_SSD_TTL`.
    ram_drop_short_ttl,
    /// Cache records that left RAM because no C stream segment could be allocated.
    ram_drop_no_space,
    /// Records copied from the new area to the hot area.
    ram_to_hot,
    /// Cache records admitted to a C stream buffer.
    ram_to_ssd,
    /// Cache segments given back because all their records had expired.
    cseg_freed_expired,
    /// Cache segments given back for lack of space.
    cseg_freed_evicted,
    /// Bytes of records copied to another cache segment when theirs was evicted.
    cseg_reinsert_bytes,
    /// Segments the cleaner has swept.
    clean_segs,
    /// Bytes the cleaner has read from the SSD.
    clean_read_bytes,
    /// Bytes of records the cleaner has copied.
    clean_copy_bytes,
    /// Segments the cleaner has quarantined.
    clean_quarantined,
    /// D0 commits submitted.
    commits,
    /// Records in those commits.
    commit_records,
    /// Zero bytes that fill the last block of each write of those commits.
    commit_pad_bytes,
    /// `Read` actions issued for GET, re-reads included.
    ssd_reads_get,
    /// `Read` actions issued to verify durable writes, re-reads included.
    ssd_reads_verify,
    /// `Read` actions issued by background work (from stage 5).
    ssd_reads_bg,
    /// Re-reads after a read that failed or returned a record that is not valid.
    read_retries,
    /// Records still not valid after the re-read.
    err_corrupt,
    /// Reads that still returned an error after the re-read.
    err_read,
    /// Current value: index slots in use.
    index_used_slots,
    /// Current value: overflow buckets in a chain.
    index_overflow_buckets,
    /// Current value: bytes of the primary table and the overflow area.
    index_bytes,
    /// Checkpoints that took effect.
    ckpt_count,
    /// Checkpoints cancelled because no SSD segment could be had.
    ckpt_aborted,
    /// D0 records replayed when the store was opened.
    recover_replayed,
    /// `Read` actions issued to verify replayed records when the store was
    /// opened, re-reads included.
    recover_verify_reads,
    /// Latest opening: microseconds until the checkpoint was loaded; 0 when there
    /// was none.
    recover_ckpt_us,
    /// Latest opening: microseconds from there until the D0 log was replayed.
    recover_replay_us,
    /// Latest opening: microseconds until the shard was `Ready`.
    recover_total_us,
    /// Durable commands that waited for a free SSD segment (D-42).
    space_waits,
}

impl Stats {
    /// The STATS reply text: one `name=value` line per counter, in table order,
    /// each line ended by `\n`.
    pub fn render(&self) -> String {
        let mut text = String::new();
        for (name, value) in self.fields() {
            // Writing to a String cannot fail.
            let _ = writeln!(text, "{name}={value}");
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Names of the table in `docs/architecture.md` section 19 up to T-7.3,
    /// in table order, written out by hand.
    const NAMES: [&str; 58] = [
        "get_cache",
        "get_durable",
        "put_cache",
        "put_durable",
        "delete_cache",
        "delete_durable",
        "hit_ram_cache",
        "hit_ram_durable",
        "hit_ssd_cache",
        "hit_ssd_durable",
        "miss_cache",
        "miss_durable",
        "client_bytes_cache",
        "client_bytes_durable",
        "ssd_bytes_d0",
        "ssd_bytes_d1",
        "ssd_bytes_d2",
        "ssd_bytes_c",
        "ssd_bytes_ckpt",
        "segs_opened",
        "segs_freed",
        "segs_free",
        "ram_segs_used",
        "full_ssd",
        "segs_pending",
        "ram_drop_cold",
        "ram_drop_expired",
        "ram_drop_short_ttl",
        "ram_drop_no_space",
        "ram_to_hot",
        "ram_to_ssd",
        "cseg_freed_expired",
        "cseg_freed_evicted",
        "cseg_reinsert_bytes",
        "clean_segs",
        "clean_read_bytes",
        "clean_copy_bytes",
        "clean_quarantined",
        "commits",
        "commit_records",
        "commit_pad_bytes",
        "ssd_reads_get",
        "ssd_reads_verify",
        "ssd_reads_bg",
        "read_retries",
        "err_corrupt",
        "err_read",
        "index_used_slots",
        "index_overflow_buckets",
        "index_bytes",
        "ckpt_count",
        "ckpt_aborted",
        "recover_replayed",
        "recover_verify_reads",
        "recover_ckpt_us",
        "recover_replay_us",
        "recover_total_us",
        "space_waits",
    ];

    #[test]
    fn fields_are_the_names_in_table_order() {
        let names: Vec<&str> = Stats::default().fields().iter().map(|f| f.0).collect();
        assert_eq!(names, NAMES);
    }

    #[test]
    fn render_gives_one_line_per_field_with_its_value() {
        let s = Stats {
            get_cache: 1,
            get_durable: 2,
            put_cache: 3,
            put_durable: 4,
            delete_cache: 5,
            delete_durable: 6,
            hit_ram_cache: 7,
            hit_ram_durable: 8,
            hit_ssd_cache: 9,
            hit_ssd_durable: 10,
            miss_cache: 11,
            miss_durable: 12,
            client_bytes_cache: 13,
            client_bytes_durable: 14,
            ssd_bytes_d0: 15,
            ssd_bytes_d1: 16,
            ssd_bytes_d2: 17,
            ssd_bytes_c: 18,
            ssd_bytes_ckpt: 19,
            segs_opened: 20,
            segs_freed: 21,
            segs_free: 22,
            ram_segs_used: 23,
            full_ssd: 24,
            segs_pending: 25,
            ram_drop_cold: 26,
            ram_drop_expired: 27,
            ram_drop_short_ttl: 28,
            ram_drop_no_space: 29,
            ram_to_hot: 30,
            ram_to_ssd: 31,
            cseg_freed_expired: 32,
            cseg_freed_evicted: 33,
            cseg_reinsert_bytes: 34,
            clean_segs: 35,
            clean_read_bytes: 36,
            clean_copy_bytes: 37,
            clean_quarantined: 38,
            commits: 39,
            commit_records: 40,
            commit_pad_bytes: 41,
            ssd_reads_get: 42,
            ssd_reads_verify: 43,
            ssd_reads_bg: 44,
            read_retries: 45,
            err_corrupt: 46,
            err_read: 47,
            index_used_slots: 48,
            index_overflow_buckets: 49,
            index_bytes: 50,
            ckpt_count: 51,
            ckpt_aborted: 52,
            recover_replayed: 53,
            recover_verify_reads: 54,
            recover_ckpt_us: 55,
            recover_replay_us: 56,
            recover_total_us: 57,
            space_waits: 58,
        };
        let text = s.render();
        assert!(text.ends_with('\n'));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), NAMES.len());
        for (i, (line, name)) in lines.iter().zip(NAMES).enumerate() {
            assert_eq!(*line, format!("{name}={}", i + 1));
        }
    }
}
