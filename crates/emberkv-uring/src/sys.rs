//! Safe wrappers around every `libc` call of the project
//! (`docs/architecture.md` sections 3 and 16).
//!
//! The raw clock fed to the core, the stop flag set by `SIGINT` and `SIGTERM`,
//! opening the file of a shard with `O_DIRECT`, allocating its space, and
//! pinning a thread to a core. Other crates call these instead of `libc`.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::fs::{self, File, OpenOptions};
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

/// User and system CPU time accumulated by all threads of the current process,
/// in microseconds (`getrusage(RUSAGE_SELF)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CpuTime {
    pub user_us: u64,
    pub sys_us: u64,
}

impl CpuTime {
    /// Total CPU time (`user_us + sys_us`) in microseconds.
    pub fn total_us(self) -> u64 {
        self.user_us.saturating_add(self.sys_us)
    }

    /// Component-wise saturating difference `self - earlier`.
    pub fn saturating_sub(self, earlier: CpuTime) -> CpuTime {
        CpuTime {
            user_us: self.user_us.saturating_sub(earlier.user_us),
            sys_us: self.sys_us.saturating_sub(earlier.sys_us),
        }
    }
}

fn timeval_to_us(tv: libc::timeval) -> u64 {
    if tv.tv_sec < 0 || tv.tv_usec < 0 {
        return 0;
    }
    let secs = u64::try_from(tv.tv_sec).unwrap_or(0);
    let usec = u64::try_from(tv.tv_usec).unwrap_or(0);
    secs.saturating_mul(1_000_000).saturating_add(usec)
}

/// Reads process-wide user and system CPU time from `getrusage(RUSAGE_SELF)`.
pub fn process_cpu_time() -> io::Result<CpuTime> {
    // SAFETY: `rusage` is a plain C struct for which all-zero bytes are valid.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `ru` is a live, writable `rusage` filled synchronously by the
    // kernel; `getrusage` keeps no pointer to it.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(CpuTime {
        user_us: timeval_to_us(ru.ru_utime),
        sys_us: timeval_to_us(ru.ru_stime),
    })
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
/// the lock-free atomic swap and the exit path are async-signal-safe.
extern "C" fn on_stop_signal(signal: libc::c_int) {
    if STOP.swap(true, Ordering::SeqCst) {
        let code = if (1..=127).contains(&signal) {
            128 + signal
        } else {
            1
        };
        exit_immediately(code, b"emberkv: second stop signal, exiting immediately\n");
    }
}

/// Makes one best-effort stderr write without taking Rust's stderr lock or
/// waiting for the destination to accept the message. Safe in a signal handler.
pub fn try_write_stderr(message: &[u8]) {
    let stderr = libc::STDERR_FILENO;
    let mut info = std::mem::MaybeUninit::<libc::statx>::uninit();
    // SAFETY: statx reads a NUL-terminated path and fills the live output
    // buffer. AT_EMPTY_PATH queries stderr itself, without remote sync.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_statx,
            libc::c_long::from(stderr),
            c"".as_ptr(),
            libc::c_long::from(libc::AT_EMPTY_PATH | libc::AT_STATX_DONT_SYNC),
            libc::c_long::from(libc::STATX_TYPE),
            info.as_mut_ptr(),
        )
    };
    if rc != 0 {
        return;
    }
    // SAFETY: statx succeeded and filled info.
    let info = unsafe { info.assume_init() };
    if info.stx_mask & libc::STATX_TYPE == 0 {
        return;
    }
    match libc::mode_t::from(info.stx_mode) & libc::S_IFMT {
        libc::S_IFSOCK => {
            // SAFETY: send reads only the live slice and retains no pointer.
            unsafe {
                libc::send(
                    stderr,
                    message.as_ptr().cast(),
                    message.len(),
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                );
            }
        }
        libc::S_IFIFO => write_nonblocking_stderr(message, libc::O_RDWR),
        libc::S_IFCHR => {
            if is_terminal(stderr) {
                write_terminal_stderr(message);
            }
        }
        libc::S_IFREG => {
            // A regular file has no reader to wait for, so a plain write is
            // enough. It moves the descriptor's offset like any other write.
            // SAFETY: write borrows the byte slice synchronously.
            unsafe {
                libc::write(stderr, message.as_ptr().cast(), message.len());
            }
        }
        _ => {}
    }
}

/// `isatty` is not on the list of async-signal-safe functions
/// (`signal-safety(7)`), so this makes the `TCGETS` system call itself.
fn is_terminal(fd: libc::c_int) -> bool {
    let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: TCGETS only writes into the buffer, which is at least as large
    // as the termios structure of the kernel; nothing reads it afterwards.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_ioctl,
            libc::c_long::from(fd),
            libc::TCGETS as libc::c_long,
            termios.as_mut_ptr(),
        )
    };
    rc == 0
}

fn write_nonblocking_stderr(message: &[u8], access: libc::c_int) {
    // Reopen so setting O_NONBLOCK does not change the inherited descriptor.
    // O_RDWR for a pipe also prevents SIGPIPE if the original reader leaves.
    // SAFETY: open reads a NUL-terminated path and takes no mode argument here.
    let fd = unsafe {
        libc::open(
            c"/proc/self/fd/2".as_ptr(),
            access | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return;
    }
    // SAFETY: write borrows the byte slice synchronously. We own and close fd.
    unsafe {
        libc::write(fd, message.as_ptr().cast(), message.len());
        libc::close(fd);
    }
}

fn write_terminal_stderr(message: &[u8]) {
    let mut block = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
    let mut previous = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: the signal-mask calls use live buffers and keep no pointers.
    // SIGTTOU must be blocked so a background process can try the write even
    // when its terminal has TOSTOP set.
    unsafe {
        if libc::sigemptyset(block.as_mut_ptr()) != 0
            || libc::sigaddset(block.as_mut_ptr(), libc::SIGTTOU) != 0
            || libc::pthread_sigmask(libc::SIG_BLOCK, block.as_ptr(), previous.as_mut_ptr()) != 0
        {
            return;
        }
        write_nonblocking_stderr(message, libc::O_WRONLY);
        libc::pthread_sigmask(libc::SIG_SETMASK, previous.as_ptr(), std::ptr::null_mut());
    }
}

/// Tries to report a fatal error and exits without flushing stdio or unwinding.
pub fn exit_immediately(code: i32, message: &[u8]) -> ! {
    try_write_stderr(message);
    // SAFETY: _exit is async-signal-safe and terminates the whole process.
    unsafe { libc::_exit(code) }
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
    // uses only signal-safe operations and is valid for the life of the process.
    let rc = unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) };
    if rc != 0 {
        return Err(last_errno());
    }
    Ok(())
}

/// Pins the inode without invoking its device or FIFO open operation.
pub fn open_regular_path(path: &Path) -> io::Result<File> {
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(path);
    let file = match opened {
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                && fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) =>
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file (dangling symlink)",
            ));
        }
        result => result?,
    };
    check_regular(&file)?;
    Ok(file)
}

fn check_regular(file: &File) -> io::Result<()> {
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(())
}

/// Opens the same pinned inode for a buffered, read-only access.
pub fn open_regular_read(path: &Path) -> io::Result<File> {
    let inode = open_regular_path(path)?;
    reopen_regular(&inode, false, 0)
}

fn reopen_regular(inode: &File, write: bool, flags: i32) -> io::Result<File> {
    reopen_through("/proc/self/fd", inode, write, flags)
}

fn reopen_through(fd_dir: &str, inode: &File, write: bool, flags: i32) -> io::Result<File> {
    // The O_PATH handle stays live, so this never follows a replaced name.
    // No O_NONBLOCK: the inode is known to be a regular file, and io_uring
    // would answer EAGAIN on some file systems instead of waiting.
    let file = OpenOptions::new()
        .read(true)
        .write(write)
        .custom_flags(flags)
        .open(format!("{fd_dir}/{}", inode.as_raw_fd()))
        .map_err(|e| {
            if e.kind() != io::ErrorKind::NotFound {
                return e;
            }
            // The descriptor is open, so it is the directory that is missing.
            // Not `NotFound`: callers read that as "the shard file is gone".
            io::Error::new(
                io::ErrorKind::Unsupported,
                format!("cannot reopen the file through {fd_dir}: is /proc mounted? ({e})"),
            )
        })?;
    check_regular(&file)?;
    Ok(file)
}

/// Opens a regular shard file for reading and writing with `O_DIRECT`. If
/// the filesystem refuses with EINVAL, retries without it when allowed.
pub fn open_shard_file(path: &Path, allow_buffered: bool) -> io::Result<File> {
    let inode = open_regular_path(path)?;
    open_direct_or(allow_buffered, |flags| reopen_regular(&inode, true, flags))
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
    fn a_missing_proc_is_not_reported_as_a_missing_file() {
        let exe = std::env::current_exe().expect("test binary");
        let inode = open_regular_path(&exe).expect("pin");
        let err = reopen_through("/nonexistent/fd", &inode, false, 0).expect_err("no /proc");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(err.to_string().contains("is /proc mounted?"), "{err}");
    }

    #[test]
    fn a_shard_file_is_opened_in_blocking_mode() {
        let path = std::env::temp_dir().join(format!("emberkv-blocking-{}", std::process::id()));
        File::create(&path).expect("create");
        let opened = open_shard_file(&path, true);
        let _ = fs::remove_file(&path);
        let file = opened.expect("open");
        let info =
            fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd())).expect("fdinfo");
        let flags = info
            .lines()
            .find_map(|line| line.strip_prefix("flags:"))
            .expect("flags line");
        let flags = i32::from_str_radix(flags.trim(), 8).expect("octal");
        assert_eq!(flags & libc::O_NONBLOCK, 0, "{flags:o}");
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

    #[test]
    fn process_cpu_time_is_monotonic_and_advances_under_cpu_work() {
        let before = process_cpu_time().expect("cpu time before");
        let mut acc = 0u64;
        for i in 0..2_000_000u64 {
            acc = acc.wrapping_mul(6364136223846793005).wrapping_add(i);
        }
        std::hint::black_box(acc);
        let after = process_cpu_time().expect("cpu time after");
        assert!(after.user_us >= before.user_us);
        assert!(after.sys_us >= before.sys_us);
        let delta = after.saturating_sub(before);
        assert_eq!(delta.total_us(), delta.user_us + delta.sys_us);
        assert!(delta.total_us() > 0, "expected CPU time to advance");
    }
}
