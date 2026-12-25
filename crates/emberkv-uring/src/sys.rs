//! Safe wrappers around every `libc` call of the project
//! (`docs/architecture.md` sections 3 and 16).
//!
//! Stage 2 has two: the raw clock fed to the core, and the stop flag set by
//! `SIGINT` and `SIGTERM`. Other crates that need a signal or a clock call
//! these instead of `libc`.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use emberkv_core::types::Time;

/// Nanoseconds per second.
const NANOS_PER_SEC: u64 = 1_000_000_000;

/// The signals that set the stop flag.
const STOP_SIGNALS: [libc::c_int; 2] = [libc::SIGINT, libc::SIGTERM];

/// Raw clock: `mono_ns` from `CLOCK_MONOTONIC`, `wall_s` from
/// `CLOCK_REALTIME`. Not clamped: the core clamps the wall clock itself
/// (`docs/architecture.md` section 4.1). A wall clock before 1970 reads as 0
/// and one past 2106 as `u32::MAX`, the ends of the field.
pub fn now() -> Time {
    let mono = clock(libc::CLOCK_MONOTONIC);
    let wall = clock(libc::CLOCK_REALTIME);
    let secs = u64::try_from(mono.tv_sec).unwrap_or(0);
    let nanos = u64::try_from(mono.tv_nsec).unwrap_or(0);
    let mono_ns = secs.saturating_mul(NANOS_PER_SEC).saturating_add(nanos);
    let wall_s = if wall.tv_sec < 0 {
        0
    } else {
        u32::try_from(wall.tv_sec).unwrap_or(u32::MAX)
    };
    Time { mono_ns, wall_s }
}

/// Reads one clock.
fn clock(id: libc::clockid_t) -> libc::timespec {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a live, writable `timespec` that the call fills in; it
    // keeps no pointer to it. `clock_gettime` can only fail with EINVAL (an
    // unknown clock) or EFAULT (a bad pointer); the two clocks used here exist
    // on every Linux, and the pointer is valid.
    let rc = unsafe { libc::clock_gettime(id, &mut ts) };
    debug_assert_eq!(rc, 0, "clock_gettime({id}) failed");
    ts
}

/// The flag `SIGINT` and `SIGTERM` set.
static STOP: AtomicBool = AtomicBool::new(false);

/// Outcome of installing the handlers, once per process: `Err(errno)` if
/// `sigaction` refused.
static INSTALLED: OnceLock<Result<(), i32>> = OnceLock::new();

// The handler stores to an atomic, which is async-signal-safe only when it
// needs no lock.
#[cfg(not(target_has_atomic = "8"))]
compile_error!("the stop flag needs lock-free byte atomics");

/// Signal handler: only sets the flag (an async-signal-safe, lock-free store).
extern "C" fn on_stop_signal(_signal: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// Installs handlers for `SIGINT` and `SIGTERM`; either signal sets the
/// returned flag instead of ending the process. Every call returns the same
/// flag; the handlers are installed by the first call only. Fails if the
/// kernel refuses a handler (then every call fails the same way).
pub fn stop_flag() -> io::Result<&'static AtomicBool> {
    match INSTALLED.get_or_init(|| STOP_SIGNALS.iter().try_for_each(|&s| install(s))) {
        Ok(()) => Ok(&STOP),
        Err(errno) => Err(io::Error::from_raw_os_error(*errno)),
    }
}

/// Makes `signal` call [`on_stop_signal`]; `Err(errno)` on failure.
fn install(signal: libc::c_int) -> Result<(), i32> {
    // SAFETY: `sigaction` is a plain C struct for which all-zero bytes are a
    // valid value (no handler, empty mask, no flags); every field used is set
    // below.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = on_stop_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // Restart system calls the signal interrupts; the loop polls the flag.
    action.sa_flags = libc::SA_RESTART;
    // SAFETY: `action.sa_mask` is a live, writable `sigset_t`; the call only
    // clears it.
    let rc = unsafe { libc::sigemptyset(&mut action.sa_mask) };
    if rc != 0 {
        return Err(last_errno());
    }
    // SAFETY: `action` is a fully initialised `sigaction` that the call only
    // reads; a null old-action pointer is allowed. The handler it installs
    // touches nothing but a lock-free atomic, so it is async-signal-safe, and
    // it is a `static` function, valid for the life of the process.
    let rc = unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) };
    if rc != 0 {
        return Err(last_errno());
    }
    Ok(())
}

/// `errno` of the last failed call.
fn last_errno() -> i32 {
    io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn unix_now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("after 1970")
            .as_secs()
    }

    // Criterion 5: two calls in a row: mono_ns does not go back; wall_s is
    // within a second of std::time::SystemTime.
    #[test]
    fn c5_now_is_monotonic_and_wall_matches_system_time() {
        let before = unix_now();
        let a = now();
        let b = now();
        let after = unix_now();
        assert!(b.mono_ns >= a.mono_ns, "{} then {}", a.mono_ns, b.mono_ns);
        for t in [a, b] {
            let wall = u64::from(t.wall_s);
            assert!(
                wall + 1 >= before && wall <= after + 1,
                "wall_s {wall} vs {before}..={after}"
            );
        }
    }

    // mono_ns counts nanoseconds of CLOCK_MONOTONIC: it advances with real
    // time at that rate, and it is not time since some recent start (the
    // driver's old clock), but since boot.
    #[test]
    fn mono_ns_is_nanoseconds_of_the_monotonic_clock() {
        let a = now();
        let started = std::time::Instant::now();
        std::thread::sleep(Duration::from_millis(20));
        let b = now();
        let real = started.elapsed();
        let step = b.mono_ns - a.mono_ns;
        assert!(step >= 20_000_000, "{step} ns over a 20 ms sleep");
        assert!(
            u128::from(step) <= real.as_nanos() + 1_000_000,
            "{step} ns over {real:?}"
        );
        // The same clock read right after, as seconds and nanoseconds.
        let ts = clock(libc::CLOCK_MONOTONIC);
        let direct = ts.tv_sec as u64 * NANOS_PER_SEC + ts.tv_nsec as u64;
        assert!(
            direct >= b.mono_ns && direct - b.mono_ns < NANOS_PER_SEC,
            "{direct} vs {}",
            b.mono_ns
        );
        // Not the wall clock in nanoseconds.
        let wall_ns = u64::from(b.wall_s) * NANOS_PER_SEC;
        assert!(b.mono_ns.abs_diff(wall_ns) > NANOS_PER_SEC);
    }
}
