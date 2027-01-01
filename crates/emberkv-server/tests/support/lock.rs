use std::fs::{File, TryLockError};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

#[track_caller]
pub(crate) fn assert_lock_released(path: &Path) {
    const TIMEOUT: Duration = Duration::from_secs(10);
    const RETRY_INTERVAL: Duration = Duration::from_millis(10);

    let file = File::open(path).unwrap_or_else(|err| panic!("open {}: {err}", path.display()));
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return,
            // A sibling test can fork while the lock is held. The child keeps
            // the open file description alive until exec closes its copy.
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(err)) => panic!("try_lock {}: {err}", path.display()),
        }
        thread::sleep(RETRY_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
        assert!(
            Instant::now() < deadline,
            "exclusive lock on {} still held after {} seconds",
            path.display(),
            TIMEOUT.as_secs()
        );
    }
}
