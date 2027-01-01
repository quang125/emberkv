//! What of INV-12 takes more than one state to see (`docs/invariants.md`): a
//! durable segment leaves `Sealed` only through `PendingFree`, and is reused
//! only after a checkpoint that began after it entered that state. The runner
//! gives the watch the state after every step of one opening.
//!
//! A checkpoint that was under way when a segment entered `PendingFree` does not
//! count: one more has to take effect.

use std::collections::BTreeMap;

use emberkv_core::api::CleanView;

/// A durable segment as last seen.
#[derive(Debug, Clone, Copy)]
struct Seen {
    seq: u64,
    sealed: bool,
    /// `Some`: `PendingFree`.
    pending: Option<Pending>,
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    /// Checkpoints in effect when first seen `PendingFree`.
    entered: u64,
    /// A checkpoint that began before was under way then, and still is.
    during: bool,
    /// The one under way then took effect or is still to: it does not count.
    skip: u64,
}

/// The durable segments of one opening of the machine.
#[derive(Debug, Default)]
pub struct Inv12Watch {
    seen: BTreeMap<u32, Seen>,
    /// A checkpoint was under way at the step before.
    running: bool,
    /// Checkpoints and LSN mark of the step before.
    ckpt: (u64, u64),
}

impl Inv12Watch {
    /// True when the checkpoint in effect is another than at the call before:
    /// from here on both superblock copies have to name it.
    pub fn took_effect(&mut self, view: &CleanView) -> bool {
        let ckpt = (view.checkpoints, view.ckpt_lsn);
        std::mem::replace(&mut self.ckpt, ckpt) != ckpt
    }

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
            // Under way both before and at this step, with none taking effect
            // between: it began before the segment became `PendingFree`.
            let during = self.running && view.ckpt_running;
            let pending = d.pending.then(|| match entered {
                None => Pending {
                    entered: view.checkpoints,
                    during,
                    skip: u64::from(during),
                },
                // It was given up without taking effect: the next one is new.
                Some(p) if p.during && !view.ckpt_running && view.checkpoints == p.entered => {
                    Pending {
                        during: false,
                        skip: 0,
                        ..p
                    }
                }
                Some(p) => Pending {
                    during: p.during && view.ckpt_running && view.checkpoints == p.entered,
                    ..p
                },
            });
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
                    pending,
                },
            );
        }
        for (seg, o) in std::mem::take(&mut self.seen) {
            returned += u64::from(left(seg, o, view.checkpoints)?);
        }
        self.seen = next;
        self.running = view.ckpt_running;
        Ok((swept, returned))
    }
}

/// The use `o` of segment `seg` is over. True when it was `PendingFree`.
fn left(seg: u32, o: Seen, checkpoints: u64) -> Result<bool, String> {
    match o.pending {
        Some(p) if checkpoints > p.entered + p.skip => Ok(true),
        Some(_) => Err(format!(
            "INV-12: segment {seg} was reused with no checkpoint begun since it became PendingFree"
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

    fn during(checkpoints: u64, running: bool, segs: &[(u32, u64, char)]) -> CleanView {
        CleanView {
            ckpt_running: running,
            ..view(checkpoints, segs)
        }
    }

    #[test]
    fn a_checkpoint_under_way_when_the_segment_became_pending_does_not_count() {
        let mut w = Inv12Watch::default();
        assert_eq!(w.see(&during(5, true, &[(0, 1, 's')])), Ok((0, 0)));
        assert_eq!(w.see(&during(5, true, &[(0, 1, 'p')])), Ok((1, 0)));
        let e = w
            .see(&during(6, false, &[(0, 9, 'o')]))
            .expect_err("it began before");
        assert!(e.starts_with("INV-12"), "{e}");
    }

    #[test]
    fn the_checkpoint_after_the_one_under_way_counts() {
        let mut w = Inv12Watch::default();
        assert!(w.see(&during(5, true, &[(0, 1, 's')])).is_ok());
        assert!(w.see(&during(5, true, &[(0, 1, 'p')])).is_ok());
        assert!(w.see(&during(6, false, &[(0, 1, 'p')])).is_ok());
        assert!(w.see(&during(6, true, &[(0, 1, 'p')])).is_ok());
        assert_eq!(w.see(&during(7, false, &[(0, 9, 'o')])), Ok((0, 1)));
    }

    #[test]
    fn a_checkpoint_given_up_does_not_raise_the_bar() {
        let mut w = Inv12Watch::default();
        assert!(w.see(&during(5, true, &[(0, 1, 's')])).is_ok());
        assert!(w.see(&during(5, true, &[(0, 1, 'p')])).is_ok());
        assert!(w.see(&during(5, false, &[(0, 1, 'p')])).is_ok());
        assert_eq!(w.see(&during(6, false, &[(0, 9, 'o')])), Ok((0, 1)));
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
