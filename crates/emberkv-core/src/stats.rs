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
    /// Cache records that left RAM because they were cold.
    ram_drop_cold,
    /// Cache records that left RAM because they had expired.
    ram_drop_expired,
    /// Records copied from the new area to the hot area.
    ram_to_hot,
    /// D0 commits submitted.
    commits,
    /// Records in those commits.
    commit_records,
    /// Zero bytes that fill the last block of each write of those commits.
    commit_pad_bytes,
    /// Current value: index slots in use.
    index_used_slots,
    /// Current value: overflow buckets in a chain.
    index_overflow_buckets,
    /// Current value: bytes of the primary table and the overflow area.
    index_bytes,
    /// D0 records replayed when the store was opened.
    recover_replayed,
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

    /// Names of the table in `docs/architecture.md` section 19 up to stage 3,
    /// in table order, written out by hand.
    const NAMES: [&str; 29] = [
        "get_cache",
        "get_durable",
        "put_cache",
        "put_durable",
        "delete_cache",
        "delete_durable",
        "hit_ram_cache",
        "hit_ram_durable",
        "miss_cache",
        "miss_durable",
        "client_bytes_cache",
        "client_bytes_durable",
        "ssd_bytes_d0",
        "ssd_bytes_ckpt",
        "segs_opened",
        "segs_freed",
        "segs_free",
        "ram_segs_used",
        "full_ssd",
        "ram_drop_cold",
        "ram_drop_expired",
        "ram_to_hot",
        "commits",
        "commit_records",
        "commit_pad_bytes",
        "index_used_slots",
        "index_overflow_buckets",
        "index_bytes",
        "recover_replayed",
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
            miss_cache: 9,
            miss_durable: 10,
            client_bytes_cache: 11,
            client_bytes_durable: 12,
            ssd_bytes_d0: 13,
            ssd_bytes_ckpt: 14,
            segs_opened: 15,
            segs_freed: 16,
            segs_free: 17,
            ram_segs_used: 18,
            full_ssd: 19,
            ram_drop_cold: 20,
            ram_drop_expired: 21,
            ram_to_hot: 22,
            commits: 23,
            commit_records: 24,
            commit_pad_bytes: 25,
            index_used_slots: 26,
            index_overflow_buckets: 27,
            index_bytes: 28,
            recover_replayed: 29,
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
