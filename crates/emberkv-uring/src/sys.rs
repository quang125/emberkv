//! Safe wrappers around every `libc` call of the project
//! (`docs/architecture.md` sections 3 and 16).
//!
//! The raw clock fed to the core, the stop flag set by `SIGINT` and `SIGTERM`,
//! opening the file of a shard with `O_DIRECT`, allocating its space, and
//! pinning a thread to a core. Other crates call these instead of `libc`.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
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

/// Signal handler: the first `SIGINT` or `SIGTERM` sets the stop flag so every
/// shard shuts down gracefully; a second signal while the flag is already set
/// exits the process immediately with a non-zero code (`128 + signal`). Both
/// the lock-free atomic swap and `_exit` are async-signal-safe.
extern "C" fn on_stop_signal(signal: libc::c_int) {
    if STOP.swap(true, Ordering::SeqCst) {
        let code = if (1..=127).contains(&signal) {
            128 + signal
        } else {
            1
        };
        // SAFETY: `_exit` is async-signal-safe (POSIX.1-2001) and terminates
        // the whole process immediately without running destructors or
        // flushing stdio buffers.
        unsafe { libc::_exit(code) };
    }
}

/// Installs handlers for `SIGINT` and `SIGTERM`: the first signal sets the
/// returned flag so shards shut down cleanly, and a second signal while the
/// flag is still set exits immediately with a non-zero code. Every call
/// returns the same flag; the handlers are installed by the first call only.
/// Fails if the kernel refuses a handler (then every call fails the same way).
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

/// Opens the file of a shard with `O_RDWR | O_DIRECT | O_CLOEXEC`. A file
/// system without `O_DIRECT` refuses with `EINVAL`: then the file is opened
/// without that flag if `allow_buffered`, else the error names `O_DIRECT`.
pub fn open_shard_file(path: &Path, allow_buffered: bool) -> io::Result<File> {
    open_direct_or(allow_buffered, |flags| {
        // std always adds O_CLOEXEC.
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(flags)
            .open(path)
    })
}

/// The decision of [`open_shard_file`]; `open` gets the flags to add.
fn open_direct_or<F>(
    allow_buffered: bool,
    mut open: impl FnMut(i32) -> io::Result<F>,
) -> io::Result<F> {
    match open(libc::O_DIRECT) {
        Err(err) if err.raw_os_error() == Some(libc::EINVAL) => {
            if allow_buffered {
                return open(0);
            }
            Err(io::Error::new(
                err.kind(),
                format!("the file system does not support O_DIRECT: {err}"),
            ))
        }
        other => other,
    }
}

/// Allocates the first `len` bytes of `file` (`fallocate`, mode 0): the file is
/// at least that long afterwards, and bytes never written read as 0.
pub fn allocate(file: &File, len: u64) -> io::Result<()> {
    let len = libc::off_t::try_from(len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("cannot allocate {len} bytes: past the largest file offset"),
        )
    })?;
    until_not_interrupted(|| {
        // SAFETY: the call takes no pointer, and `file` keeps the fd open for
        // the whole call.
        match unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, len) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    })
}

/// Core numbers a `cpu_set_t` has room for.
const CORE_LIMIT: usize = libc::CPU_SETSIZE as usize;

/// The cores the calling thread may run on, in ascending order. Asked before
/// any thread is pinned, these are the cores the process is allowed to use:
/// `taskset` and a cpuset narrow the list.
pub fn allowed_cores() -> io::Result<Vec<usize>> {
    let mut set = no_cores();
    // SAFETY: `set` is a live, writable `cpu_set_t` and the size passed is its
    // own size, so the kernel writes inside it. Pid 0 is the calling thread.
    let rc = unsafe { libc::sched_getaffinity(0, std::mem::size_of_val(&set), &mut set) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((0..CORE_LIMIT)
        // SAFETY: `core` is below `CPU_SETSIZE`, so the bit is inside `set`,
        // which the call only reads.
        .filter(|&core| unsafe { libc::CPU_ISSET(core, &set) })
        .collect())
}

/// Lets the calling thread run on `core` only; other threads keep their cores.
/// Fails if the process is not allowed to use `core`.
pub fn pin_current_thread(core: usize) -> io::Result<()> {
    if core >= CORE_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "core {core} is past the last core number {}",
                CORE_LIMIT - 1
            ),
        ));
    }
    let mut set = no_cores();
    // SAFETY: `core` is below `CPU_SETSIZE` (checked above), so the bit written
    // is inside `set`.
    unsafe { libc::CPU_SET(core, &mut set) };
    // SAFETY: `set` is a live `cpu_set_t` that the call only reads, and the size
    // passed is its own size. Pid 0 is the calling thread.
    let rc = unsafe { libc::sched_setaffinity(0, std::mem::size_of_val(&set), &set) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A `cpu_set_t` without any core.
fn no_cores() -> libc::cpu_set_t {
    // SAFETY: `cpu_set_t` is a plain array of integers, for which all-zero bytes
    // are a valid value: the empty set.
    unsafe { std::mem::zeroed() }
}

/// Makes `call` again for as long as a signal interrupts it (`EINTR`).
fn until_not_interrupted(mut call: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    loop {
        match call() {
            Err(err) if err.raw_os_error() == Some(libc::EINTR) => {}
            result => return result,
        }
    }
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

    fn os<F>(errno: i32) -> io::Result<F> {
        Err(io::Error::from_raw_os_error(errno))
    }

    // Criterion 4: a file system that refuses O_DIRECT is opened again without
    // it only if that is allowed; the error names O_DIRECT otherwise.
    #[test]
    fn c4_open_falls_back_only_when_buffered_io_is_allowed() {
        let mut flags = Vec::new();
        let mut refuse = |f: i32| {
            flags.push(f);
            if f & libc::O_DIRECT != 0 {
                return os(libc::EINVAL);
            }
            Ok("buffered")
        };
        assert_eq!(open_direct_or(true, &mut refuse).expect("open"), "buffered");
        let err = open_direct_or(false, &mut refuse).expect_err("refused");
        assert!(err.to_string().contains("O_DIRECT"), "{err}");
        assert_eq!(flags, [libc::O_DIRECT, 0, libc::O_DIRECT]);
    }

    #[test]
    fn open_does_not_fall_back_on_success_or_on_other_errors() {
        for allow in [false, true] {
            let mut calls = 0;
            let direct = open_direct_or(allow, |f| {
                calls += 1;
                Ok(f)
            });
            assert_eq!((direct.expect("open"), calls), (libc::O_DIRECT, 1));
            let mut calls = 0;
            let err = open_direct_or::<()>(allow, |_| {
                calls += 1;
                os(libc::ENOENT)
            })
            .expect_err("missing");
            assert_eq!((err.raw_os_error(), calls), (Some(libc::ENOENT), 1));
        }
        // The second try may fail too.
        let err = open_direct_or::<()>(true, |_| os(libc::EINVAL)).expect_err("refused twice");
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }

    #[test]
    fn only_an_interrupted_call_is_made_again() {
        for last in [None, Some(libc::ENOSPC)] {
            let mut calls = 0;
            let result = until_not_interrupted(|| {
                calls += 1;
                match last {
                    _ if calls < 3 => os(libc::EINTR),
                    Some(errno) => os(errno),
                    None => Ok(()),
                }
            });
            assert_eq!(result.err().and_then(|e| e.raw_os_error()), last);
            assert_eq!(calls, 3);
        }
    }

    #[test]
    fn pinning_moves_only_the_calling_thread_to_an_allowed_core() {
        let before = allowed_cores().expect("cores");
        assert!(!before.is_empty());
        assert!(before.windows(2).all(|w| w[0] < w[1]), "{before:?}");
        for &core in [before.first(), before.last()].into_iter().flatten() {
            let pinned = std::thread::spawn(move || {
                pin_current_thread(core).expect("pin");
                allowed_cores().expect("cores")
            });
            assert_eq!(pinned.join().expect("join"), [core]);
        }
        assert_eq!(allowed_cores().expect("cores"), before);
    }

    #[test]
    fn pinning_to_a_core_that_cannot_be_used_is_an_error() {
        let before = allowed_cores().expect("cores");
        for core in [CORE_LIMIT, usize::MAX] {
            let err = pin_current_thread(core).expect_err("no such number");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        if !before.contains(&(CORE_LIMIT - 1)) {
            let err = pin_current_thread(CORE_LIMIT - 1).expect_err("no such core");
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        }
        assert_eq!(allowed_cores().expect("cores"), before);
    }

    #[test]
    fn allocate_reports_errors() {
        let file = File::open("/dev/null").expect("open");
        let err = allocate(&file, u64::MAX).expect_err("no file is that long");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        // Read-only: the error of the kernel comes through.
        let err = allocate(&file, 4096).expect_err("read-only");
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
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
