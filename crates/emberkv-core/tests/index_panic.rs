//! `Index::remove_where` when its predicate panics. Lives outside `src`
//! because catching the panic needs `std::panic`, which the core lint keeps
//! out of the crate's sources.

use std::panic::{catch_unwind, AssertUnwindSafe};

use emberkv_core::consts::{REC_ALIGN, SEG_HDR};
use emberkv_core::index::{Index, Probe};
use emberkv_core::types::{Addr, Class, KeyHash, SegId, Slot};

/// Distinct valid address number `n`.
fn addr(n: u32) -> Addr {
    Addr::new(SegId(n / 1000 + 1), SEG_HDR + (n % 1000) * REC_ALIGN).expect("valid address")
}

/// Probe of bucket `b` with the smallest `hm` that lands there.
fn probe(nbuckets: u32, b: u32, tag: u16, class: Class) -> Probe {
    let hm = (u64::from(b) << 32).div_ceil(u64::from(nbuckets));
    let hm = u32::try_from(hm).expect("hm fits u32");
    assert_eq!(KeyHash(u64::from(hm) << 16).bucket(nbuckets), b);
    Probe { hm, tag, class }
}

fn all_slots(ix: &Index) -> Vec<(u32, Slot)> {
    let mut v = Vec::new();
    ix.for_each_slot(|b, s| v.push((b, s)));
    v
}

#[test]
fn remove_where_keeps_used_slots_right_when_the_predicate_panics() {
    let nb = 10;
    let p = probe(nb, 2, 0, Class::Cache);
    let mut ix = Index::new(nb);
    ix.insert(p, addr(1), 0, 0).expect("insert");
    ix.insert(p, addr(2), 0, 0).expect("insert");
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        ix.remove_where(|_, s| {
            assert!(s.addr() != addr(2), "predicate fails on the second slot");
            true
        })
    }));
    assert!(outcome.is_err());
    let left = Slot::new(addr(2), 0, Class::Cache, 0, 0);
    assert_eq!(all_slots(&ix), vec![(2, left)]);
    assert_eq!(ix.used_slots(), 1);
    // The structural check of the unit tests is private; check what the public
    // API shows instead: the count matches the scan, no overflow bucket is in
    // use, and the slot is still found.
    assert_eq!(ix.used_slots(), all_slots(&ix).len() as u64);
    assert_eq!(ix.overflow_buckets(), 0);
    assert_eq!(ix.candidates(p).iter().collect::<Vec<_>>(), vec![left]);
}
