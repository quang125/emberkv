//! Virtual clock of the simulator (docs/sim.md section 1).

/// Virtual clock: `mono_ns` and `wall_s`. It only moves when the simulator moves it and
/// never goes backwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Clock {
    /// Monotonic time in nanoseconds.
    pub mono_ns: u64,
    /// Wall-clock time in whole seconds.
    pub wall_s: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_starts_at_zero() {
        assert_eq!(
            Clock::default(),
            Clock {
                mono_ns: 0,
                wall_s: 0
            }
        );
    }
}
