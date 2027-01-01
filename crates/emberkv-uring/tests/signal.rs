//! Tests of the signal-driven stop flag of `emberkv_uring::sys`
//! (T-2.9 acceptance 6 and T-8.4 acceptance 2).
//!
//! The stop flag and signal handlers are process-wide and stay installed once
//! registered, so each test runs its signal-handling body in its own
//! subprocess. Neither test installs handlers or delivers signals in the test
//! runner process, so the tests cannot disturb each other even when run in
//! parallel.

use std::io;
use std::net::SocketAddr;
use std::os::unix::thread::JoinHandleExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use emberkv_core::api::{Action, DiskView, Event, Machine, Phase};
use emberkv_core::consts::{KEY_MAX, VAL_MAX};
use emberkv_core::types::Time;
use emberkv_proto::{Hello, PROTO_VER};
use emberkv_uring::{sys, Driver};

/// Longest to wait for any step.
const TIMEOUT: Duration = Duration::from_secs(10);
/// Poll step while waiting.
const POLL_STEP: Duration = Duration::from_millis(1);
/// Pause after the driver's first tick, so it is inside a ring wait (an idle
/// wait lasts 100 ms) when the signal arrives.
const SETTLE: Duration = Duration::from_millis(20);
/// The contract: `run` returns within a second of `Stopped`; here `Stopped`
/// follows the signal at once.
const STOP_LATEST: Duration = Duration::from_secs(1);
/// Drivers stopped by a signal sent to their own thread.
const THREAD_ROUNDS: usize = 3;

fn hello() -> Hello {
    Hello {
        proto_ver: PROTO_VER,
        shard_id: 0,
        nshards: 1,
        hash_seed: 0,
        key_max: KEY_MAX as u16,
        val_max: VAL_MAX as u32,
    }
}

/// Stops at once on `Shutdown`, as a stage-2 shard does; counts what it sees.
struct Counting {
    shutdowns: Arc<AtomicUsize>,
    ticks: Arc<AtomicUsize>,
    other_events: Arc<AtomicUsize>,
}

impl Machine for Counting {
    fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
        if matches!(ev, Event::Shutdown) {
            self.shutdowns.fetch_add(1, Ordering::SeqCst);
            out.push(Action::Stopped);
        } else {
            self.other_events.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn tick(&mut self, _now: Time, _out: &mut Vec<Action>) {
        self.ticks.fetch_add(1, Ordering::SeqCst);
    }
    fn check_invariants(&self, _disk: &dyn DiskView) -> Result<(), String> {
        Ok(())
    }
    fn phase(&self) -> Phase {
        Phase::Ready
    }
}

#[derive(Default, Clone)]
struct Counts {
    shutdowns: Arc<AtomicUsize>,
    ticks: Arc<AtomicUsize>,
    other_events: Arc<AtomicUsize>,
}

/// A driver run by the signal flag on its own thread, with no connection.
struct Running {
    counts: Counts,
    thread: thread::JoinHandle<(io::Result<()>, Instant)>,
}

fn start() -> Running {
    let counts = Counts::default();
    let machine_counts = counts.clone();
    let (ready_tx, ready_rx) = mpsc::channel();
    let thread = thread::spawn(move || {
        let machine = Counting {
            shutdowns: machine_counts.shutdowns,
            ticks: machine_counts.ticks,
            other_events: machine_counts.other_events,
        };
        let listen = SocketAddr::from(([127, 0, 0, 1], 0));
        let mut driver = Driver::new(machine, listen, hello()).expect("Driver::new");
        let flag = sys::stop_flag().expect("stop_flag");
        let _ = ready_tx.send(());
        let result = driver.run(flag);
        (result, Instant::now())
    });
    ready_rx.recv_timeout(TIMEOUT).expect("driver ready");
    // In the loop, then idle inside a ring wait.
    wait_until("the first tick", || counts.ticks.load(Ordering::SeqCst) > 0);
    thread::sleep(SETTLE);
    Running { counts, thread }
}

impl Running {
    /// Waits for `run` to return; checks it returned `Ok(())` within
    /// `STOP_LATEST` of `sent`, after exactly one `Shutdown` and nothing else.
    fn expect_stopped(self, sent: Instant, how: &str) {
        let deadline = Instant::now() + TIMEOUT;
        while !self.thread.is_finished() {
            assert!(Instant::now() < deadline, "{how}: run did not return");
            thread::sleep(POLL_STEP);
        }
        let (result, returned) = self.thread.join().expect("driver thread");
        if let Err(err) = result {
            panic!("{how}: run returned Err: {err}");
        }
        let took = returned.duration_since(sent);
        assert!(took < STOP_LATEST, "{how}: run took {took:?}");
        assert_eq!(self.counts.shutdowns.load(Ordering::SeqCst), 1, "{how}");
        assert_eq!(self.counts.other_events.load(Ordering::SeqCst), 0, "{how}");
    }
}

fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(POLL_STEP);
    }
}

/// Sends `signal` (a `kill` signal name) to this whole test process.
fn signal_process(signal: &str) {
    let status = std::process::Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(std::process::id().to_string())
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{signal} failed");
}

/// Sends SIGTERM to one thread of this process, so that it is that thread's
/// ring wait the signal interrupts.
fn sigterm_thread<T>(thread: &thread::JoinHandle<T>) {
    let target = thread.as_pthread_t();
    // SAFETY: `target` names a thread that has not been joined or detached
    // (its `JoinHandle` is borrowed for the whole call), so it is a valid
    // pthread id; `pthread_kill` reads nothing else of ours.
    let rc = unsafe { libc::pthread_kill(target, libc::SIGTERM) };
    assert_eq!(rc, 0, "pthread_kill: {}", io::Error::from_raw_os_error(rc));
}

fn flag_set(flag: &AtomicBool) -> bool {
    flag.load(Ordering::SeqCst)
}

// Acceptance 6: after sys::stop_flag, SIGTERM (and SIGINT) sent to this
// process sets the flag and does not kill the process, and a second call
// returns the same flag. With a running driver and no events at all, SIGTERM
// makes run return Ok(()): sent to the process, and sent to the driver's own
// thread, where it interrupts the ring wait with EINTR. Runs in a subprocess
// so signals and handlers never touch the parent test binary.
#[test]
fn c6_signals_set_the_stop_flag_and_stop_an_idle_driver() {
    const ENV_CHILD: &str = "EMBERKV_SIGNAL_C6_CHILD";

    if std::env::var_os(ENV_CHILD).is_some() {
        let flag = sys::stop_flag().expect("stop_flag");
        assert!(std::ptr::eq(flag, sys::stop_flag().expect("stop_flag")));

        flag.store(false, Ordering::SeqCst);
        signal_process("TERM");
        wait_until("the flag after SIGTERM", || flag_set(flag));
        flag.store(false, Ordering::SeqCst);
        signal_process("INT");
        wait_until("the flag after SIGINT", || flag_set(flag));

        // An idle driver, stopped by SIGTERM to the process.
        flag.store(false, Ordering::SeqCst);
        let running = start();
        let sent = Instant::now();
        signal_process("TERM");
        running.expect_stopped(sent, "SIGTERM to the process");

        // Idle drivers, each stopped by SIGTERM to its own thread while it waits.
        for round in 0..THREAD_ROUNDS {
            flag.store(false, Ordering::SeqCst);
            let running = start();
            let sent = Instant::now();
            sigterm_thread(&running.thread);
            running.expect_stopped(
                sent,
                &format!("SIGTERM to the driver thread, round {round}"),
            );
        }
        return;
    }

    let exe = std::env::current_exe().expect("current_exe");
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            "c6_signals_set_the_stop_flag_and_stop_an_idle_driver",
            "--nocapture",
        ])
        .env(ENV_CHILD, "1")
        .output()
        .expect("spawn subprocess");
    assert!(
        out.status.success(),
        "c6 signal subprocess failed ({}):\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

struct ChildGuard(Option<std::process::Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            if matches!(c.try_wait(), Ok(None)) {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

// T-8.4 acceptance 2: a second SIGTERM while the stop flag is already set
// terminates the process immediately with a non-zero exit code. Runs in a
// subprocess so the test runner itself is never terminated and no signal
// handler is installed in the parent process.
#[test]
fn second_sigterm_while_stopping_exits_immediately_with_nonzero_code() {
    const ENV_MARKER: &str = "EMBERKV_SIGNAL_SECOND_SIGTERM_MARKER";

    if let Ok(marker) = std::env::var(ENV_MARKER) {
        let flag = sys::stop_flag().expect("stop_flag");
        let ready = format!("{marker}.ready");
        std::fs::write(&ready, b"ready").expect("write ready marker");
        wait_until("first SIGTERM", || flag_set(flag));
        // Signal the parent that the first SIGTERM was observed, then stay
        // alive until the second SIGTERM terminates the process directly.
        std::fs::write(&marker, b"stopping").expect("write stopping marker");
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            thread::sleep(POLL_STEP);
        }
        panic!("second SIGTERM never terminated the subprocess");
    }

    let marker_dir =
        std::env::temp_dir().join(format!("emberkv-signal-second-term-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&marker_dir);
    std::fs::create_dir_all(&marker_dir).expect("create marker dir");
    let marker = marker_dir.join("state");
    let ready = marker_dir.join("state.ready");

    let exe = std::env::current_exe().expect("current_exe");
    let child = std::process::Command::new(exe)
        .args([
            "--exact",
            "second_sigterm_while_stopping_exits_immediately_with_nonzero_code",
        ])
        .env(ENV_MARKER, &marker)
        .spawn()
        .expect("spawn subprocess");
    let mut guard = ChildGuard(Some(child));

    let send_sigterm = |pid: u32| {
        let status = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -TERM failed");
    };

    wait_until("subprocess ready", || ready.exists());
    let pid = guard.0.as_ref().expect("child").id();
    send_sigterm(pid);
    wait_until("subprocess observed first SIGTERM", || marker.exists());
    assert!(
        guard
            .0
            .as_mut()
            .expect("child")
            .try_wait()
            .expect("try_wait")
            .is_none(),
        "first SIGTERM must not exit the process"
    );

    send_sigterm(pid);
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = guard
            .0
            .as_mut()
            .expect("child")
            .try_wait()
            .expect("try_wait")
        {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "second SIGTERM did not exit the subprocess"
        );
        thread::sleep(POLL_STEP);
    };
    guard.0.take();
    let _ = std::fs::remove_dir_all(&marker_dir);

    assert_eq!(
        status.code(),
        Some(128 + libc::SIGTERM),
        "expected non-zero exit code from second SIGTERM, got {status:?}"
    );
}
