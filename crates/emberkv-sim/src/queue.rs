//! Event queue of the simulator, ordered by (virtual time, insertion sequence)
//! (docs/sim.md section 2).

use std::collections::BTreeMap;

/// Events ordered by `(at_ns, sequence)`: earliest time first, and events with the same
/// time in the order they were pushed.
#[derive(Debug, Clone)]
pub struct EventQueue<T> {
    events: BTreeMap<(u64, u64), T>,
    next_seq: u64,
}

impl<T> EventQueue<T> {
    /// Creates an empty queue.
    pub fn new() -> Self {
        EventQueue {
            events: BTreeMap::new(),
            next_seq: 0,
        }
    }

    /// Schedules `item` at virtual time `at_ns`.
    pub fn push(&mut self, at_ns: u64, item: T) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.events.insert((at_ns, seq), item);
    }

    /// Removes and returns the event with the smallest `(time, sequence)` key.
    pub fn pop(&mut self) -> Option<(u64, T)> {
        self.events
            .pop_first()
            .map(|((at_ns, _seq), item)| (at_ns, item))
    }

    /// Removes every event. The sequence counter keeps counting.
    pub fn clear(&mut self) {
        self.events.clear();
    }

    /// Number of queued events.
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Whether the queue holds no events.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

impl<T> Default for EventQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::Rng;

    // Acceptance 5: two events at the same time leave in push order.
    #[test]
    fn same_time_is_fifo() {
        let mut q = EventQueue::new();
        q.push(100, "first");
        q.push(100, "second");
        assert_eq!(q.pop(), Some((100, "first")));
        assert_eq!(q.pop(), Some((100, "second")));
        assert_eq!(q.pop(), None);

        // Also when an earlier event is pushed in between.
        q.push(5, "a");
        q.push(1, "x");
        q.push(5, "b");
        assert_eq!(q.pop(), Some((1, "x")));
        assert_eq!(q.pop(), Some((5, "a")));
        assert_eq!(q.pop(), Some((5, "b")));
    }

    // Acceptance 6: 10 000 random events leave in non-decreasing time order
    // (and same-time events in push order).
    #[test]
    fn random_events_leave_in_time_order() {
        const EVENTS: usize = 10_000;
        const TIME_RANGE: u64 = 1000; // small, so that many events share a time
        let mut rng = Rng::new(1);
        let mut q = EventQueue::new();
        for i in 0..EVENTS {
            q.push(rng.below(TIME_RANGE), i);
        }
        assert_eq!(q.len(), EVENTS);

        let mut popped = 0usize;
        let mut last: Option<(u64, usize)> = None;
        while let Some((t, i)) = q.pop() {
            if let Some((lt, li)) = last {
                assert!(t >= lt, "time went back: {lt} then {t}");
                if t == lt {
                    assert!(i > li, "same-time events out of push order");
                }
            }
            last = Some((t, i));
            popped += 1;
        }
        assert_eq!(popped, EVENTS);
        assert!(q.is_empty());
    }

    #[test]
    fn len_clear_default() {
        let mut q: EventQueue<u8> = EventQueue::default();
        assert!(q.is_empty());
        assert_eq!(q.len(), 0);
        q.push(3, 1);
        q.push(2, 2);
        assert_eq!(q.len(), 2);
        assert!(!q.is_empty());
        q.clear();
        assert!(q.is_empty());
        assert_eq!(q.pop(), None);
        // Ordering still holds after a clear.
        q.push(7, 3);
        q.push(7, 4);
        assert_eq!(q.pop(), Some((7, 3)));
        assert_eq!(q.pop(), Some((7, 4)));
    }
}
