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
    /// PUT commands of the cache group that were accepted.
    put_cache,
    /// DELETE commands of the cache group that were accepted.
    delete_cache,
    /// Cache GETs answered with a value from RAM.
    hit_ram_cache,
    /// Cache GETs answered with `NOT_FOUND`.
    miss_cache,
    /// Key plus value bytes of the accepted cache PUTs.
    client_bytes_cache,
    /// Current value: RAM segments in use.
    ram_segs_used,
    /// Cache records that left RAM because they were cold.
    ram_drop_cold,
    /// Cache records that left RAM because they had expired.
    ram_drop_expired,
    /// Records copied from the new area to the hot area.
    ram_to_hot,
    /// Current value: index slots in use.
    index_used_slots,
    /// Current value: overflow buckets in a chain.
    index_overflow_buckets,
    /// Current value: bytes of the primary table and the overflow area.
    index_bytes,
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

    /// Stage-2 names of the table in `docs/architecture.md` section 19, in
    /// table order, written out by hand.
    const STAGE2_NAMES: [&str; 13] = [
        "get_cache",
        "put_cache",
        "delete_cache",
        "hit_ram_cache",
        "miss_cache",
        "client_bytes_cache",
        "ram_segs_used",
        "ram_drop_cold",
        "ram_drop_expired",
        "ram_to_hot",
        "index_used_slots",
        "index_overflow_buckets",
        "index_bytes",
    ];

    #[test]
    fn fields_are_the_stage2_names_in_table_order() {
        let names: Vec<&str> = Stats::default().fields().iter().map(|f| f.0).collect();
        assert_eq!(names, STAGE2_NAMES);
    }

    #[test]
    fn render_gives_one_line_per_field_with_its_value() {
        let s = Stats {
            get_cache: 1,
            put_cache: 2,
            delete_cache: 3,
            hit_ram_cache: 4,
            miss_cache: 5,
            client_bytes_cache: 6,
            ram_segs_used: 7,
            ram_drop_cold: 8,
            ram_drop_expired: 9,
            ram_to_hot: 10,
            index_used_slots: 11,
            index_overflow_buckets: 12,
            index_bytes: 13,
        };
        let text = s.render();
        assert!(text.ends_with('\n'));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), STAGE2_NAMES.len());
        for (i, (line, name)) in lines.iter().zip(STAGE2_NAMES).enumerate() {
            assert_eq!(*line, format!("{name}={}", i + 1));
        }
    }
}
