//! `try_write_stderr` runs in a signal handler, so it must not call `isatty`,
//! which is not async-signal-safe. This binary replaces `isatty` to see it.

use std::fs::File;
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};

static WATCHING: AtomicBool = AtomicBool::new(false);
static CALLED: AtomicBool = AtomicBool::new(false);

#[no_mangle]
extern "C" fn isatty(fd: libc::c_int) -> libc::c_int {
    if fd == libc::STDERR_FILENO && WATCHING.load(Ordering::SeqCst) {
        CALLED.store(true, Ordering::SeqCst);
    }
    let mut termios = MaybeUninit::<libc::termios>::uninit();
    // SAFETY: TCGETS only writes into the live buffer.
    libc::c_int::from(unsafe { libc::ioctl(fd, libc::TCGETS, termios.as_mut_ptr()) } == 0)
}

#[test]
fn writing_to_a_character_device_does_not_call_isatty() {
    let null = File::options().write(true).open("/dev/null").expect("open");
    // SAFETY: dup and dup2 take descriptors only; `saved` is closed below.
    let saved = unsafe { libc::dup(libc::STDERR_FILENO) };
    assert!(saved >= 0);
    // SAFETY: both descriptors are open.
    assert!(unsafe { libc::dup2(null.as_raw_fd(), libc::STDERR_FILENO) } >= 0);
    WATCHING.store(true, Ordering::SeqCst);
    emberkv_uring::sys::try_write_stderr(b"message\n");
    WATCHING.store(false, Ordering::SeqCst);
    // SAFETY: `saved` is the original stderr, owned here.
    unsafe {
        libc::dup2(saved, libc::STDERR_FILENO);
        libc::close(saved);
    }
    assert!(!CALLED.load(Ordering::SeqCst));
}
