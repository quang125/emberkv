//! What of INV-12 takes more than one state to see (`docs/invariants.md`): a
//! durable segment leaves `Sealed` only through `PendingFree`, and is reused
//! only after a checkpoint that began after it entered that state. The runner
//! gives the watch the state after every step of one opening.
//!
//! The cleaner rests while a checkpoint runs, so no checkpoint is under way when
//! a segment enters `PendingFree`: any that takes effect later began later.

use std::collections::BTreeMap;

use emberkv_core::api::CleanView;

/// A durable segment as last seen.
#[derive(Debug, Clone, Copy)]
struct Seen {
    seq: u64,
    sealed: bool,
    /// `Some`: `PendingFree`, with the checkpoints in effect when first seen so.
    pending: Option<u64>,
}

/// The durable segments of one opening of the machine.
#[derive(Debug, Default)]
pub struct Inv12Watch {
    seen: BTreeMap<u32, Seen>,
}

impl Inv12Watch {
    /// Compares `view` with the one before. Returns how many segments became
    /// `PendingFree` and how many left it.
    pub fn see(&mut self, view: &CleanView) -> Result<(u64, u64), String> {
        let (mut swept, mut returned) = (0, 0);
        let mut next = BTreeMap::new();
        for d in &view.durable {
            let old = self.seen.remove(&d.seg);
            let same = old.filter(|o| o.seq == d.seq);
            if let Some(o) = old.filter(|o| o.seq != d.seq) {
                returned += u64::from(left(d.seg, o, view.checkpoints)?);
            }
            let entered = same.and_then(|o| o.pending);
            if entered.is_some() && !d.pending {
                return Err(format!(
                    "INV-12: segment {} is no longer PendingFree",
                    d.seg
                ));
            }
            if same.is_some_and(|o| o.sealed) && !d.sealed && !d.pending {
                return Err(format!("INV-12: segment {} is no longer Sealed", d.seg));
            }
            swept += u64::from(d.pending && entered.is_none());
            next.insert(
                d.seg,
                Seen {
                    seq: d.seq,
                    sealed: d.sealed,
                    pending: d.pending.then(|| entered.unwrap_or(view.checkpoints)),
                },
            );
        }
        for (seg, o) in std::mem::take(&mut self.seen) {
            returned += u64::from(left(seg, o, view.checkpoints)?);
        }
        self.seen = next;
        Ok((swept, returned))
    }
}

/// The use `o` of segment `seg` is over. True when it was `PendingFree`.
fn left(seg: u32, o: Seen, checkpoints: u64) -> Result<bool, String> {
    match o.pending {
        Some(entered) if checkpoints > entered => Ok(true),
        Some(_) => Err(format!(
            "INV-12: segment {seg} was reused with no checkpoint since it became PendingFree"
        )),
        None if o.sealed => Err(format!("INV-12: segment {seg} left Sealed without a sweep")),
        None => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use emberkv_core::api::DurableSeg;

    use super::*;

    fn view(checkpoints: u64, segs: &[(u32, u64, char)]) -> CleanView {
        let durable = segs
            .iter()
            .map(|&(seg, seq, state)| DurableSeg {
                seg,
                seq,
                sealed: state == 's',
                pending: state == 'p',
            })
            .collect();
        CleanView {
            checkpoints,
            durable,
            ..CleanView::default()
        }
    }

    #[test]
    fn sweep_checkpoint_reuse_is_allowed() {
        let mut w = Inv12Watch::default();
        assert_eq!(w.see(&view(3, &[(0, 1, 'o')])), Ok((0, 0)));
        assert_eq!(w.see(&view(3, &[(0, 1, 's')])), Ok((0, 0)));
        assert_eq!(w.see(&view(3, &[(0, 1, 'p')])), Ok((1, 0)));
        assert_eq!(w.see(&view(3, &[(0, 1, 'p')])), Ok((0, 0)));
        assert_eq!(w.see(&view(4, &[(0, 9, 'o')])), Ok((0, 1)));
    }

    #[test]
    fn a_sealed_segment_that_goes_without_a_sweep_is_inv_12() {
        for after in [&[][..], &[(0, 2, 'o')][..], &[(0, 1, 'o')][..]] {
            let mut w = Inv12Watch::default();
            assert!(w.see(&view(1, &[(0, 1, 's')])).is_ok());
            let e = w.see(&view(2, after)).expect_err("no sweep");
            assert!(e.starts_with("INV-12"), "{e}");
        }
    }

    #[test]
    fn reuse_with_no_checkpoint_since_is_inv_12() {
        for after in [&[][..], &[(0, 2, 'o')][..], &[(0, 1, 's')][..]] {
            let mut w = Inv12Watch::default();
            assert!(w.see(&view(5, &[(0, 1, 's')])).is_ok());
            assert!(w.see(&view(5, &[(0, 1, 'p')])).is_ok());
            let e = w.see(&view(5, after)).expect_err("too soon");
            assert!(e.starts_with("INV-12"), "{e}");
        }
    }
}
