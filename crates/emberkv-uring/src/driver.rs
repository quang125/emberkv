//! The io_uring control layer: runs a [`Machine`] over the network and on the
//! file of its shard (`docs/architecture.md` sections 4.3 and 16).
//!
//! One driver is one thread and one ring. It listens on a TCP address, accepts
//! connections, receives into each connection's buffer, cuts request frames
//! with `emberkv-proto`, and turns them into [`Event::Request`]s. The machine's
//! [`Action::Reply`]s are encoded and sent back on the right connection.
//! `HELLO` and frames that `parse_request` already rejects are answered here
//! without the machine.
//!
//! Memory safety rests on one rule: a buffer lent to the kernel (the free tail
//! of a connection's read buffer for a receive, the unsent part of its write
//! buffer for a send) stays allocated and untouched until the operation's
//! completion has been reaped. [`Conn`] enforces "untouched" with its
//! in-flight flags; the driver enforces "allocated" by dropping a connection
//! only when nothing of it is in flight, and by draining the ring (or leaking
//! the buffers) when it is dropped itself. The buffer of a file operation is
//! owned by its [`FileOp`], which stays in the table of [`FileOps`] just as
//! long.
//!
//! File operations are submitted in the order of the actions, except that a
//! write waits for the earlier `Trim`s it touches (`file.rs`). None is ever
//! tried again: that is up to the machine.
//!
//! Flow control (`docs/protocol.md` section 5 rule 4): a connection with
//! `CONN_PENDING_MAX` unanswered requests is neither parsed further nor read
//! until a response's last byte is written. Timers: the loop wakes by the
//! earliest pending [`Action::WakeAt`]. Stop: the stop flag becomes one
//! [`Event::Shutdown`]; the loop runs on until [`Action::Stopped`].

#![deny(clippy::undocumented_unsafe_blocks)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io::{self, Read, Write};
use std::marker::PhantomData;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use emberkv_core::api::{Action, Event, Machine, Op, Response};
use emberkv_core::types::Time;
use emberkv_proto::{Hello, Opcode, Parsed, RequestFrame, ResponseFrame, Status};
use io_uring::{opcode, squeue, types, IoUring};

use crate::conn::{Answer, Conn};
use crate::file::{read_result, sync_result, window, write_result, FileOp, FileOps};
use crate::sys;

/// Submission queue size of the ring. The completion queue is twice this; the
/// kernel keeps overflowing completions (`IORING_FEAT_NODROP`).
const RING_ENTRIES: u32 = 1024;

/// Longest single wait for a completion. The stop flag is checked between
/// waits, so `run` notices it within about this long (the contract allows 1 s).
const IDLE_WAIT: Duration = Duration::from_millis(100);

/// How long dropping a driver waits for the kernel to finish or cancel the
/// operations still in flight before it leaks their buffers instead.
const DROP_DRAIN_WAIT: Duration = Duration::from_secs(1);
/// One wait step of that drain.
const DROP_DRAIN_STEP: Duration = Duration::from_millis(10);

/// After the machine stops, how long `run` keeps writing out the responses it
/// queued before returning anyway (a client that does not read must not hold
/// up the stop; the contract asks for a return within 1 s of `Stopped`).
const STOP_FLUSH_WAIT: Duration = Duration::from_millis(500);

/// Pause after the kernel refused to take operations for now and had no
/// completion to reap either, so that the loop does not spin meanwhile.
const REFUSED_PAUSE: Duration = Duration::from_millis(1);

/// Maximum number of events processed before draining emitted actions into
/// connection send buffers, keeping peak simultaneously live `Response::Value`
/// allocations small and preventing heap-trim page-zeroing churn on bursts.
const EVENT_CHUNK: usize = 32;

/// How a `Trim` is done: the range reads as 0 and the file keeps its space.
/// `PUNCH_HOLE` would give the space back, and a later write could then find
/// the file system full.
const TRIM_MODE: i32 = libc::FALLOC_FL_ZERO_RANGE | libc::FALLOC_FL_KEEP_SIZE;

// ---------------------------------------------------------------------------
// user_data: kind of operation in the top byte, id below: the connection's, or
// the sequence number of a file operation (an `IoId` needs all 64 bits)
// ---------------------------------------------------------------------------

/// Bit position of the operation kind in `user_data`.
const KIND_SHIFT: u32 = 56;
/// Mask of the id in `user_data`; connection ids and the sequence numbers of
/// file operations do not exceed it.
pub(crate) const ID_MASK: u64 = (1 << KIND_SHIFT) - 1;
/// First connection id. Ids are never reused within a driver, so a late reply
/// to a closed connection cannot reach a newer one.
const FIRST_CONN_ID: u64 = 1;
/// Connection id carried by operations that belong to no connection.
const NO_CONN: u64 = 0;

/// What an operation in the ring is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Kind {
    Accept = 1,
    Recv = 2,
    Send = 3,
    Cancel = 4,
    Read = 5,
    Write = 6,
    Sync = 7,
    Trim = 8,
    Wake = 9,
}

impl Kind {
    const ALL: [Kind; 9] = [
        Kind::Accept,
        Kind::Recv,
        Kind::Send,
        Kind::Cancel,
        Kind::Read,
        Kind::Write,
        Kind::Sync,
        Kind::Trim,
        Kind::Wake,
    ];

    fn from_code(code: u8) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| *k as u8 == code)
    }
}

/// Packs an operation kind and an id into `user_data`.
fn pack(kind: Kind, id: u64) -> u64 {
    debug_assert!(id <= ID_MASK, "id {id} too large");
    (u64::from(kind as u8) << KIND_SHIFT) | (id & ID_MASK)
}

/// Inverse of [`pack`]; `None` for a kind this driver never submits.
fn unpack(user_data: u64) -> Option<(Kind, u64)> {
    // The shift leaves at most 8 bits.
    let kind = Kind::from_code((user_data >> KIND_SHIFT) as u8)?;
    Some((kind, user_data & ID_MASK))
}

/// The connection id after `id`, staying in `FIRST_CONN_ID..=ID_MASK`.
fn next_conn_id(id: u64) -> u64 {
    match id.checked_add(1) {
        Some(next) if next <= ID_MASK => next,
        // Only after 2^56 connections.
        _ => FIRST_CONN_ID,
    }
}

// ---------------------------------------------------------------------------
// Translation between frames and machine types
// ---------------------------------------------------------------------------

/// The machine operation of a well-formed request; `None` for `HELLO`, which
/// the driver answers itself.
fn op_of(frame: RequestFrame) -> Option<Op> {
    let RequestFrame {
        opcode,
        class,
        ttl_s,
        key,
        value,
        ..
    } = frame;
    match opcode {
        Opcode::Hello => None,
        Opcode::Get => Some(Op::Get { class, key }),
        Opcode::Put => Some(Op::Put {
            class,
            key,
            value,
            ttl_s,
        }),
        Opcode::Delete => Some(Op::Delete { class, key }),
        Opcode::Stats => Some(Op::Stats),
    }
}

/// The response frame of a machine reply, by the status table of
/// `docs/protocol.md` section 3: `Value` and `Stats` are `OK` with a payload.
fn response_frame(req_id: u32, resp: Response) -> ResponseFrame {
    let (status, payload) = match resp {
        Response::Ok => (Status::Ok, Vec::new()),
        Response::Value(value) => (Status::Ok, value),
        Response::NotFound => (Status::NotFound, Vec::new()),
        Response::Stats(text) => (Status::Ok, text.into_bytes()),
        Response::ErrFull => (Status::ErrFull, Vec::new()),
        Response::ErrTooLarge => (Status::ErrTooLarge, Vec::new()),
        Response::ErrBadRequest => (Status::ErrBadRequest, Vec::new()),
        Response::ErrWrongShard => (Status::ErrWrongShard, Vec::new()),
        Response::ErrCorrupt => (Status::ErrCorrupt, Vec::new()),
        Response::ErrShuttingDown => (Status::ErrShuttingDown, Vec::new()),
        Response::ErrNotReady => (Status::ErrNotReady, Vec::new()),
    };
    ResponseFrame {
        status,
        req_id,
        payload,
    }
}

/// The error `run` returns for a file action when the driver has no file.
fn unsupported(action: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("action {action} is not supported: the driver was opened without a file"),
    )
}

/// The ring entry of a file operation, with its kind. The entry points into
/// the buffer `op` owns.
fn file_entry(fd: types::Fd, op: &mut FileOp) -> (Kind, squeue::Entry) {
    match op {
        FileOp::Read { offset, buf, .. } => {
            let len = op_len(buf.len());
            let entry = opcode::Read::new(fd, buf.as_mut_ptr(), len).offset(*offset);
            (Kind::Read, entry.build())
        }
        FileOp::Write { offset, buf, .. } => {
            let bytes = window(buf).unwrap_or_default();
            let len = op_len(bytes.len());
            let entry = opcode::Write::new(fd, bytes.as_ptr(), len).offset(*offset);
            (Kind::Write, entry.build())
        }
        FileOp::Sync { .. } => {
            let entry = opcode::Fsync::new(fd).flags(types::FsyncFlags::DATASYNC);
            (Kind::Sync, entry.build())
        }
        FileOp::Trim { offset, len } => {
            let entry = opcode::Fallocate::new(fd, *len)
                .offset(*offset)
                .mode(TRIM_MODE);
            (Kind::Trim, entry.build())
        }
    }
}

/// Length of a buffer as the kernel takes it. [`FileOps`] refuses longer ones,
/// so nothing is cut off here.
fn op_len(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

/// The error `run` returns for `Action::Fatal`; its message holds the reason.
fn fatal(reason: &str) -> io::Error {
    io::Error::other(format!("the machine stopped on a fatal error: {reason}"))
}

/// `scale <= 1`: `now` unchanged. Otherwise `mono_ns` is unchanged and
/// `wall_s = start_wall_s + (now.mono_ns - start_mono_ns) * scale / 1e9`,
/// computed in `u128` and saturating at `u32::MAX`. A `now` before the start
/// counts as the start.
pub(crate) fn scale_wall(now: Time, start_mono_ns: u64, start_wall_s: u32, scale: u32) -> Time {
    if scale <= 1 {
        return now;
    }
    let elapsed = u128::from(now.mono_ns.saturating_sub(start_mono_ns));
    let added = elapsed * u128::from(scale) / 1_000_000_000;
    let wall = (u128::from(start_wall_s) + added).min(u128::from(u32::MAX));
    Time {
        mono_ns: now.mono_ns,
        wall_s: wall as u32,
    }
}

/// How long the loop may wait for completions: `IDLE_WAIT`, or less to wake
/// by the deadline `wake_ns` (on the clock of `sys::now`), if one is pending.
fn wait_time(now_ns: u64, wake_ns: Option<u64>) -> Duration {
    match wake_ns {
        Some(at) => IDLE_WAIT.min(Duration::from_nanos(at.saturating_sub(now_ns))),
        None => IDLE_WAIT,
    }
}

// ---------------------------------------------------------------------------
// Ring setup
// ---------------------------------------------------------------------------

/// Opens the ring with `SINGLE_ISSUER` and `DEFER_TASKRUN`; if the kernel
/// refuses, opens it again without them and prints a warning
/// (`docs/architecture.md` section 16). The flag is true when the two flags
/// are on. Fails if the kernel lacks a feature the loop needs.
fn open_ring() -> io::Result<(IoUring, bool)> {
    let (ring, flags_on) = open_ring_with(
        || {
            IoUring::builder()
                .setup_single_issuer()
                .setup_defer_taskrun()
                .build(RING_ENTRIES)
        },
        || IoUring::new(RING_ENTRIES),
    )?;
    if !ring.params().is_feature_ext_arg() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "io_uring lacks IORING_FEAT_EXT_ARG (kernel 5.11 or later is required)",
        ));
    }
    Ok((ring, flags_on))
}

/// The fallback logic of [`open_ring`], with the two ways to open passed in.
fn open_ring_with<R>(
    flagged: impl FnOnce() -> io::Result<R>,
    plain: impl FnOnce() -> io::Result<R>,
) -> io::Result<(R, bool)> {
    match flagged() {
        Ok(ring) => Ok((ring, true)),
        Err(err) => {
            let warning = format!(
                "emberkv-uring: warning: the kernel refused IORING_SETUP_SINGLE_ISSUER | \
                 IORING_SETUP_DEFER_TASKRUN ({err}); opening the ring without them\n"
            );
            sys::try_write_stderr(warning.as_bytes());
            plain().map(|ring| (ring, false))
        }
    }
}

/// True for an `io_uring_enter` error saying a signal arrived during the call
/// (`docs/architecture.md` section 16): not an error, the loop carries on.
fn is_interrupted(err: &io::Error) -> bool {
    err.raw_os_error() == Some(libc::EINTR)
}

/// True for an `io_uring_enter` error after which the loop just reaps what is
/// there: the wait timed out, a signal arrived, or completions overflowed.
fn is_transient_enter_error(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::ETIME | libc::EBUSY | libc::EAGAIN)
    ) || is_interrupted(err)
}

/// True for a receive or send result that asks to try again. The driver cancels
/// only the operations of a connection it is closing, and those never get here;
/// `ECANCELED` on any other comes from the kernel, which may give up a blocked
/// operation while signals are pending on the driver's thread.
fn is_retry(res: i32) -> bool {
    res == -libc::EAGAIN || res == -libc::EINTR || res == -libc::ECANCELED
}

/// True for an accept result saying the process or system is out of file
/// descriptors or memory. Accepting again at once would fail the same way, so
/// the accept waits out one `IDLE_WAIT` first.
fn is_resource_shortage(res: i32) -> bool {
    [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM]
        .iter()
        .any(|&errno| res == -errno)
}

/// Cross-thread wakeup handle for [`Driver::run_embedded`].
#[derive(Clone)]
pub struct Waker {
    tx: Arc<UnixStream>,
    signaled: Arc<AtomicBool>,
}

impl Waker {
    /// Wakes the driver thread if it is not already scheduled to wake.
    /// Push messages to the channel before calling this.
    pub fn wake(&self) {
        if self.signaled.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Err(err) = (&*self.tx).write_all(&[1]) {
            // A full socket already holds bytes that wake the driver, which
            // clears the flag when it drains them. Any other failure may have
            // left nothing to wake it, so the next call has to write again.
            if err.kind() != io::ErrorKind::WouldBlock {
                self.signaled.store(false, Ordering::SeqCst);
            }
        }
    }
}

/// Receiving half of a wakeup pair, owned by [`Driver::run_embedded`].
pub struct WakeReceiver {
    rx: UnixStream,
    signaled: Arc<AtomicBool>,
}

/// Creates a `(Waker, WakeReceiver)` pair backed by a non-blocking Unix socket
/// pair, so embedded callers can wake an `io_uring` driver thread without TCP.
pub fn wake_pair() -> io::Result<(Waker, WakeReceiver)> {
    let (tx, rx) = UnixStream::pair()?;
    tx.set_nonblocking(true)?;
    rx.set_nonblocking(true)?;
    let signaled = Arc::new(AtomicBool::new(false));
    Ok((
        Waker {
            tx: Arc::new(tx),
            signaled: signaled.clone(),
        },
        WakeReceiver { rx, signaled },
    ))
}

// ---------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------

/// Runs one [`Machine`] over the network, and on a file if it has one, on one
/// io_uring.
///
/// `new`, `with_file`, or `with_file_embedded`, and `run`/`run_embedded`, must
/// be called on the same thread (the ring is opened with `SINGLE_ISSUER`); the
/// driver is neither `Send` nor `Sync`, so the compiler enforces that. Dropping
/// the driver closes every connection, the listening socket and the file.
pub struct Driver<M: Machine> {
    machine: M,
    /// Encoded `HELLO` payload, sent as is.
    hello_payload: Vec<u8>,
    ring: IoUring,
    listener: Option<TcpListener>,
    local_addr: Option<SocketAddr>,
    conns: BTreeMap<u64, Conn>,
    next_conn: u64,
    /// Optional wakeup socket for [`Driver::run_embedded`].
    wake_rx: Option<UnixStream>,
    /// True while a `PollAdd` on `wake_rx` is in the ring.
    wake_in_flight: bool,
    /// Set when the `PollAdd` on `wake_rx` completes.
    wake_fired: bool,
    /// The file of the shard; without one, file actions are errors.
    file: Option<File>,
    /// File operations that wait or are with the kernel; owns their buffers.
    files: FileOps,
    /// Operations pushed to the ring whose completion has not been reaped.
    /// Every operation this driver submits has exactly one completion.
    in_flight: u64,
    /// Socket operations and cancels that found the submission queue full while
    /// the kernel took nothing, oldest first. The kernel has never seen them:
    /// they are not in `in_flight`. Never more than an accept and, for each
    /// connection, a receive, a send and their cancels.
    backlog: VecDeque<squeue::Entry>,
    /// Store time scale for measurement runs: `(scale, mono_ns, wall_s)` of the
    /// moment [`Driver::with_wall_scale`] was called. `None` means real time.
    wall_scale: Option<(u32, u64, u32)>,
    /// Pending `WakeAt` deadlines (`mono_ns` of `sys::now`); the loop wakes by
    /// the first, and drops each once the clock has passed it.
    wakes: BTreeSet<u64>,
    /// `Event::Shutdown` has been handed to the machine.
    shutdown_sent: bool,
    /// The machine emitted `Action::Stopped`: it takes no more events, and
    /// the driver only writes out what is queued, then `run` returns.
    stopped: bool,
    /// Events of the current batch, in completion order.
    events: Vec<Event>,
    /// Reusable chunk buffer for feeding events to `Machine::handle_batch`.
    event_chunk: Vec<Event>,
    /// Actions of the current batch, in emitted order.
    actions: Vec<Action>,
    /// Reaped completions: `(user_data, result)`.
    completions: Vec<(u64, i32)>,
    /// Connections with response bytes to send.
    to_flush: Vec<u64>,
    /// Set after an accept failed for lack of fds or memory: no accept is armed
    /// until this time.
    accept_paused_until: Option<Instant>,
    /// Makes the type `!Send` and `!Sync`: the ring belongs to the thread that
    /// opened it.
    _one_thread: PhantomData<*mut ()>,
    /// What `Drop` saw, for the tests.
    #[cfg(test)]
    drop_record: std::rc::Rc<std::cell::Cell<Option<DropRecord>>>,
    /// Which receives and sends are with the kernel, for the tests.
    #[cfg(test)]
    ledger: std::rc::Rc<std::cell::RefCell<Ledger>>,
    /// For the tests: handing over a full submission queue fails with this
    /// errno; the second field counts how often it was tried.
    #[cfg(test)]
    submit_fault: Option<(i32, u32)>,
    /// The same for the call that waits for completions.
    #[cfg(test)]
    wait_fault: Option<(i32, u32)>,
}

/// What `Drop` saw: operations in flight when it started (and how many of them
/// were file operations) and when it let the buffers go, and whether it leaked
/// them.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DropRecord {
    in_flight_at_start: u64,
    files_at_start: usize,
    in_flight_at_release: u64,
    leaked: bool,
}

/// Test-only record of the buffers lent to the kernel. A receive or send is
/// counted from the moment it is pushed until its completion is reaped; each
/// `Conn` carries a [`FreeProbe`](crate::conn::FreeProbe) that, when the
/// `Conn` is freed, notes whether one of its operations was still counted. File
/// operations are recorded the same way, by sequence number.
#[cfg(test)]
#[derive(Debug, Default)]
struct Ledger {
    /// Operations of any kind pushed so far.
    pushed: u64,
    /// Receives and sends with the kernel, by connection id.
    with_kernel: BTreeMap<u64, u32>,
    /// Connections freed so far.
    freed: Vec<u64>,
    /// Connections freed while one of their operations was with the kernel.
    freed_too_early: Vec<u64>,
    /// File operations in the order they were pushed.
    files_pushed: Vec<(Kind, u64)>,
    /// File operations with the kernel, by sequence number.
    files_with_kernel: BTreeSet<u64>,
    /// File operations whose table entry was let go.
    files_freed: Vec<u64>,
    /// Those let go while they were with the kernel.
    files_freed_too_early: Vec<u64>,
}

#[cfg(test)]
impl Ledger {
    /// Notes that the operation with this `user_data` is with the kernel.
    fn lent(&mut self, user_data: u64) {
        self.pushed += 1;
        match unpack(user_data) {
            Some((Kind::Recv | Kind::Send, id)) => {
                *self.with_kernel.entry(id).or_default() += 1;
            }
            Some((kind @ (Kind::Read | Kind::Write | Kind::Sync | Kind::Trim), seq)) => {
                self.files_pushed.push((kind, seq));
                assert!(self.files_with_kernel.insert(seq), "number {seq} reused");
            }
            _ => {}
        }
    }

    /// Notes that the completion of the operation with this `user_data` has
    /// been reaped.
    fn returned(&mut self, user_data: u64) {
        match unpack(user_data) {
            Some((Kind::Recv | Kind::Send, id)) => {
                if let Some(count) = self.with_kernel.get_mut(&id) {
                    *count = count.saturating_sub(1);
                }
            }
            Some((Kind::Read | Kind::Write | Kind::Sync | Kind::Trim, seq)) => {
                self.files_with_kernel.remove(&seq);
            }
            _ => {}
        }
    }

    /// Notes that file operation `seq` left the table.
    fn file_freed(&mut self, seq: u64) {
        self.files_freed.push(seq);
        if self.files_with_kernel.contains(&seq) {
            self.files_freed_too_early.push(seq);
        }
    }

    /// Notes that connection `id` was freed.
    fn freed(&mut self, id: u64) {
        self.freed.push(id);
        if self.with_kernel.get(&id).is_some_and(|&n| n > 0) {
            self.freed_too_early.push(id);
        }
    }
}

impl<M: Machine> Driver<M> {
    /// Opens the ring, listens on `listen` and arms the first accept.
    /// `hello` is the payload of every `HELLO` answer. The driver has no file:
    /// `run` fails on `Read`, `Write`, `Sync` and `Trim`.
    pub fn new(machine: M, listen: SocketAddr, hello: Hello) -> io::Result<Self> {
        // Without the two flags the ring works the same, only slower; the
        // warning has been printed.
        let (ring, _flags_on) = open_ring()?;
        // On Unix, std sets SO_REUSEADDR before binding, so a restarted server
        // gets its port back while old connections linger
        // (`docs/architecture.md` section 16).
        let listener = TcpListener::bind(listen)?;
        Self::assemble(ring, Some(listener), hello, None, machine, Vec::new())
    }

    /// Like [`Driver::new`], for a machine that works on `file`, on a listening
    /// socket opened by the caller. `open` makes the machine: it is called
    /// once, on this thread, when the ring and the file are ready, and the
    /// actions it emits are carried out at once (`Fatal` becomes the error
    /// returned). Clients can connect while the machine is still booting.
    ///
    /// `file` may be open with `O_DIRECT` or without; see
    /// [`sys::open_shard_file`].
    pub fn with_file(
        listener: TcpListener,
        hello: Hello,
        file: File,
        open: impl FnOnce(Time, &mut Vec<Action>) -> M,
    ) -> io::Result<Self> {
        let (ring, _flags_on) = open_ring()?;
        let mut actions = Vec::new();
        let machine = open(sys::now(), &mut actions);
        Self::assemble(ring, Some(listener), hello, Some(file), machine, actions)
    }

    /// Like [`Driver::with_file`], without a TCP listener, for in-process
    /// callers driven by [`Driver::run_embedded`].
    pub fn with_file_embedded(
        file: File,
        open: impl FnOnce(Time, &mut Vec<Action>) -> M,
    ) -> io::Result<Self> {
        let (ring, _flags_on) = open_ring()?;
        let mut actions = Vec::new();
        let machine = open(sys::now(), &mut actions);
        let hello = Hello {
            proto_ver: emberkv_proto::PROTO_VER,
            shard_id: 0,
            nshards: 1,
            hash_seed: 0,
            key_max: 0,
            val_max: 0,
        };
        Self::assemble(ring, None, hello, Some(file), machine, actions)
    }

    /// Builds the driver, arms the first accept (if a listener is present) and
    /// carries out `actions`.
    fn assemble(
        ring: IoUring,
        listener: Option<TcpListener>,
        hello: Hello,
        file: Option<File>,
        machine: M,
        actions: Vec<Action>,
    ) -> io::Result<Self> {
        let local_addr = match &listener {
            Some(l) => Some(l.local_addr()?),
            None => None,
        };
        let mut hello_payload = Vec::new();
        hello.encode(&mut hello_payload);
        let mut driver = Driver {
            machine,
            hello_payload,
            ring,
            listener,
            local_addr,
            conns: BTreeMap::new(),
            next_conn: FIRST_CONN_ID,
            wake_rx: None,
            wake_in_flight: false,
            wake_fired: false,
            file,
            files: FileOps::default(),
            in_flight: 0,
            backlog: VecDeque::new(),
            wall_scale: None,
            wakes: BTreeSet::new(),
            shutdown_sent: false,
            stopped: false,
            events: Vec::new(),
            event_chunk: Vec::with_capacity(EVENT_CHUNK),
            actions,
            completions: Vec::new(),
            to_flush: Vec::new(),
            accept_paused_until: None,
            _one_thread: PhantomData,
            #[cfg(test)]
            drop_record: Default::default(),
            #[cfg(test)]
            ledger: Default::default(),
            #[cfg(test)]
            submit_fault: None,
            #[cfg(test)]
            wait_fault: None,
        };
        if driver.listener.is_some() {
            driver.arm_accept()?;
        }
        driver.perform_actions(&mut None)?;
        driver.submit_files()?;
        Ok(driver)
    }

    /// Store time runs `scale` times as fast as real time from this call on.
    /// 0 counts as 1; 1 changes nothing. For measurement only: the `wall_s`
    /// given to the machine moves ahead of the real clock. `WakeAt` deadlines
    /// stay on the real `mono_ns`.
    pub fn with_wall_scale(mut self, scale: u32) -> Self {
        self.wall_scale = if scale <= 1 {
            None
        } else {
            let now = sys::now();
            Some((scale, now.mono_ns, now.wall_s))
        };
        self
    }

    /// The address the driver listens on; tells the port chosen for port 0.
    /// Panics if the driver was opened with [`Driver::with_file_embedded`].
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr.expect("driver has no listener")
    }

    /// Runs the loop of `docs/architecture.md` section 4.3 until the machine
    /// stops.
    ///
    /// Each turn waits for completions (no longer than `IDLE_WAIT`, nor past
    /// the earliest pending `WakeAt`), turns them into events and calls
    /// `handle` for each, calls `tick` once, then carries out the actions in
    /// emitted order. `Time` comes from [`sys::now`].
    ///
    /// Once `stop` is set (it is checked every turn), the machine gets one
    /// `Event::Shutdown` and the loop goes on serving until the machine emits
    /// `Action::Stopped`. Then the responses already queued are written out
    /// for up to `STOP_FLUSH_WAIT`, and `run` returns `Ok(())`. A machine that
    /// emits `Stopped` without being asked has stopped too; if it did so while
    /// it was opened, it is not called at all.
    ///
    /// `Action::Fatal` makes `run` return an error holding its reason; so does
    /// a file action that breaks the alignment rules, or any file action
    /// (`Unsupported`) if the driver has no file. Actions after the failing one
    /// are not carried out. A file operation that fails is not an error of
    /// `run`: the machine gets the result. `Trim`s still unfinished when the
    /// machine stops are not waited for.
    ///
    /// A peer that shuts down its sending side still gets every reply to the
    /// requests already handed to the machine; the connection is closed (and
    /// the machine gets `ConnClosed`) once the last one is written. An accept
    /// that fails for lack of fds or memory is retried only after `IDLE_WAIT`.
    ///
    /// After `run` returns `Ok(())` the machine has stopped: calling `run`
    /// again only writes out what is still queued and returns. After it
    /// returns `Err`, the driver must not be run again, only dropped: the error
    /// may have cut a batch of completions short, leaving some connections that
    /// never read or write again.
    /// A connection accepted in the part of the
    /// batch that was cut off is never taken over: its fd stays open until
    /// the process exits.
    pub fn run(&mut self, stop: &AtomicBool) -> io::Result<()> {
        while !self.stopped {
            self.run_turn(
                |d, _now| {
                    if !d.shutdown_sent && stop.load(Ordering::Acquire) {
                        d.shutdown_sent = true;
                        d.events.push(Event::Shutdown);
                    }
                },
                &mut None,
            )?;
        }
        self.finish_sends()
    }

    /// Runs the same event loop without TCP, waking whenever `wake` is
    /// signaled (plus file completions and `WakeAt` timers). `on_turn` receives
    /// the current machine reference and event queue to drain caller events;
    /// `on_reply` receives every `Action::Reply`.
    pub fn run_embedded(
        &mut self,
        wake: WakeReceiver,
        mut on_turn: impl FnMut(&M, &mut Vec<Event>),
        mut on_reply: impl FnMut(u64, u32, Response),
    ) -> io::Result<()> {
        if self.wake_rx.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "run_embedded may only be called once per Driver",
            ));
        }
        let signaled = wake.signaled;
        self.wake_rx = Some(wake.rx);
        self.wake_fired = true;
        let mut on_reply_ref: Option<&mut dyn FnMut(u64, u32, Response)> = Some(&mut on_reply);
        while !self.stopped {
            if self.wake_fired {
                self.wake_fired = false;
                self.drain_wake(&signaled);
            }
            on_turn(&self.machine, &mut self.events);
            if !self.stopped {
                self.arm_wake()?;
            }
            self.run_turn(
                |d, _now| {
                    if d.wake_fired {
                        d.wake_fired = false;
                        d.drain_wake(&signaled);
                        on_turn(&d.machine, &mut d.events);
                    }
                },
                &mut on_reply_ref,
            )?;
        }
        Ok(())
    }

    /// One turn of `docs/architecture.md` section 4.3, shared by [`Self::run`]
    /// and [`Self::run_embedded`].
    fn run_turn(
        &mut self,
        before_handle: impl FnOnce(&mut Self, Time),
        on_reply: &mut Option<&mut dyn FnMut(u64, u32, Response)>,
    ) -> io::Result<()> {
        let timeout = if self.events.is_empty() {
            wait_time(sys::now().mono_ns, self.wakes.first().copied())
        } else {
            Duration::ZERO
        };
        self.wait(timeout)?;
        self.push_backlog()?;
        self.reap()?;
        self.submit_files()?;
        self.resume_accept()?;
        let real = sys::now();
        // Every deadline up to now is served by this turn's tick.
        while self.wakes.first().is_some_and(|&at| at <= real.mono_ns) {
            self.wakes.pop_first();
        }
        let now = match self.wall_scale {
            Some((scale, mono, wall)) => scale_wall(real, mono, wall, scale),
            None => real,
        };
        before_handle(self, now);
        let mut events = std::mem::take(&mut self.events);
        if events.len() <= EVENT_CHUNK {
            self.machine
                .handle_batch(now, &mut events, &mut self.actions);
            self.events = events;
        } else {
            let mut chunk = std::mem::take(&mut self.event_chunk);
            let mut drain = events.drain(..);
            let mut err = None;
            while !drain.as_slice().is_empty() {
                chunk.clear();
                for _ in 0..EVENT_CHUNK {
                    let Some(ev) = drain.next() else {
                        break;
                    };
                    chunk.push(ev);
                }
                self.machine
                    .handle_batch(now, &mut chunk, &mut self.actions);
                if let Err(e) = self.perform_actions(on_reply) {
                    err = Some(e);
                    break;
                }
            }
            drop(drain);
            chunk.clear();
            self.event_chunk = chunk;
            events.clear();
            self.events = events;
            if let Some(e) = err {
                return Err(e);
            }
        }
        self.machine.tick(now, &mut self.actions);
        self.perform_actions(on_reply)?;
        self.submit_files()?;
        self.flush()
    }

    /// Arms a `PollAdd` on `wake_rx` if none is currently in flight.
    fn arm_wake(&mut self) -> io::Result<()> {
        if self.wake_in_flight {
            return Ok(());
        }
        let Some(rx) = &self.wake_rx else {
            return Ok(());
        };
        let entry = opcode::PollAdd::new(types::Fd(rx.as_raw_fd()), libc::POLLIN as u32)
            .build()
            .user_data(pack(Kind::Wake, NO_CONN));
        self.wake_in_flight = true;
        // SAFETY: `PollAdd` references no user memory and only polls
        // `self.wake_rx`, which stays open until `Drop` has drained or timed out.
        let res = unsafe { self.push(&entry) };
        if res.is_err() {
            self.wake_in_flight = false;
        }
        res
    }

    /// Drains all pending wakeup bytes and clears the coalescing flag.
    fn drain_wake(&mut self, signaled: &AtomicBool) {
        if let Some(rx) = self.wake_rx.as_mut() {
            let mut buf = [0u8; 64];
            while let Ok(n) = rx.read(&mut buf) {
                if n == 0 {
                    break;
                }
            }
        }
        signaled.store(false, Ordering::SeqCst);
    }

    /// After `Stopped`: writes out the queued responses, but gives up after
    /// `STOP_FLUSH_WAIT`. Nothing reaches the machine any more; new
    /// connections are closed, no connection is read and no waiting file
    /// operation (only `Trim`s can be left) is submitted.
    fn finish_sends(&mut self) -> io::Result<()> {
        let deadline = Instant::now() + STOP_FLUSH_WAIT;
        loop {
            self.events.clear();
            self.flush()?;
            if !self.conns.values().any(|c| !c.closing && c.has_unsent()) {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            self.wait(left.min(IDLE_WAIT))?;
            self.push_backlog()?;
            self.reap()?;
        }
    }

    /// Submits queued operations and waits up to `timeout` for at least one
    /// completion. A timeout, or a signal arriving during the wait (EINTR),
    /// ends the wait without error; the caller then reaps what is there.
    ///
    /// With a backlog it only submits and does not wait: once the kernel has
    /// taken the queue, there is room for the backlog. If the kernel refuses
    /// and nothing is there to reap, it pauses for `REFUSED_PAUSE`.
    fn wait(&mut self, timeout: Duration) -> io::Result<()> {
        let timeout = if self.backlog.is_empty() {
            timeout
        } else {
            Duration::ZERO
        };
        match self.submit_and_wait(timeout) {
            Ok(_) => Ok(()),
            Err(err) if is_transient_enter_error(&err) => {
                let refused = matches!(err.raw_os_error(), Some(libc::EBUSY | libc::EAGAIN));
                if refused && self.ring.completion().is_empty() {
                    std::thread::sleep(REFUSED_PAUSE);
                }
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// The system call of [`Driver::wait`].
    fn submit_and_wait(&mut self, timeout: Duration) -> io::Result<usize> {
        #[cfg(test)]
        if let Some((errno, tries)) = &mut self.wait_fault {
            *tries += 1;
            return Err(io::Error::from_raw_os_error(*errno));
        }
        let timeout = types::Timespec::from(timeout);
        let args = types::SubmitArgs::new().timespec(&timeout);
        self.ring.submitter().submit_with_args(1, &args)
    }

    /// Pushes one operation to the submission queue, making room by submitting
    /// to the kernel when the queue is full. If the kernel takes nothing for
    /// now, or older operations wait already, the operation joins the backlog,
    /// which [`Driver::push_backlog`] pushes in order on the next turn: to the
    /// caller it is in flight either way. After an error the kernel never sees
    /// the entry.
    ///
    /// # Safety
    ///
    /// Every buffer the entry points to must stay allocated, and must be
    /// neither read nor written by this process (beyond what the operation's
    /// direction allows the kernel), until the entry's completion is reaped or
    /// the backlog is cleared with the entry in it.
    /// Every fd it names must stay open at least until the entry has been
    /// submitted; the kernel then holds its own reference to the file.
    unsafe fn push(&mut self, entry: &squeue::Entry) -> io::Result<()> {
        // SAFETY: forwarded from this function's contract.
        if !self.backlog.is_empty() || !unsafe { self.try_push(entry) }? {
            self.backlog.push_back(entry.clone());
        }
        Ok(())
    }

    /// Pushes the backlog, oldest first, until it is empty or the kernel takes
    /// nothing for now; the rest then waits for the next turn.
    fn push_backlog(&mut self) -> io::Result<()> {
        while let Some(entry) = self.backlog.pop_front() {
            // SAFETY: the caller of `push` promised to keep the buffers and the
            // fd of this entry until its completion is reaped, and the backlog
            // has not been cleared since.
            let pushed = unsafe { self.try_push(&entry) };
            if !matches!(pushed, Ok(true)) {
                self.backlog.push_front(entry);
                return pushed.map(|_| ());
            }
        }
        Ok(())
    }

    /// Like [`Driver::push`], but without the backlog: gives up when the queue is full and the
    /// kernel takes nothing for now: `Ok(false)`, and the kernel never sees the
    /// entry.
    ///
    /// # Safety
    ///
    /// As for [`Driver::push`]; nothing is asked of the caller after
    /// `Ok(false)` or an error.
    unsafe fn try_push(&mut self, entry: &squeue::Entry) -> io::Result<bool> {
        // SAFETY: forwarded from this function's contract.
        let mut pushed = unsafe { self.ring.submission().push(entry) }.is_ok();
        if !pushed {
            match self.submit_full_queue() {
                Ok(_) => {}
                Err(err) if is_transient_enter_error(&err) => return Ok(false),
                Err(err) => return Err(err),
            }
            // SAFETY: forwarded from this function's contract; the first push
            // failed, so the entry is in the queue at most once.
            pushed = unsafe { self.ring.submission().push(entry) }.is_ok();
        }
        if pushed {
            self.in_flight += 1;
            #[cfg(test)]
            self.ledger.borrow_mut().lent(entry.get_user_data());
        }
        Ok(pushed)
    }

    /// Hands the entries of a full submission queue to the kernel.
    fn submit_full_queue(&mut self) -> io::Result<usize> {
        #[cfg(test)]
        if let Some((errno, tries)) = &mut self.submit_fault {
            *tries += 1;
            return Err(io::Error::from_raw_os_error(*errno));
        }
        self.ring.submit()
    }

    /// Submits waiting file operations, in order, as far as the limits of
    /// [`FileOps`] and the submission queue allow. What does not fit waits for
    /// the next turn. The backlog has the first claim on the queue: while there
    /// is one, nothing is submitted here.
    fn submit_files(&mut self) -> io::Result<()> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        if !self.backlog.is_empty() {
            return Ok(());
        }
        let fd = types::Fd(file.as_raw_fd());
        while let Some((seq, op)) = self.files.start_next() {
            let (kind, entry) = file_entry(fd, op);
            let entry = entry.user_data(pack(kind, seq));
            // SAFETY: a sync or a `Trim` points to no memory of ours. The
            // buffer of a read or a write is a heap allocation owned by its
            // `FileOp` (for a shared write, by the `Rc` it holds), which
            // `start_next` has already moved into the table `self.files`;
            // moving the `FileOp` does not move the allocation. What keeps it
            // allocated, in place and untouched until the completion is reaped:
            // - an entry leaves the table only in `on_file`, that is after its
            //   completion was reaped, whether the operation succeeded or
            //   failed, or by `put_back` below, when the kernel never saw it;
            // - nothing reads or changes the buffer of an entry in the table. A
            //   machine that keeps another `Rc` of a shared buffer can only
            //   read it, and the kernel only reads it too;
            // - when `run` returns, on a stop, by error or by panic,
            //   `self.files` is left as it is, so the buffers live on until the
            //   driver is dropped;
            // - `Drop` cancels every operation and waits until none is in
            //   flight before `self.files` is dropped; if they do not all
            //   complete within `DROP_DRAIN_WAIT`, it leaks `self.files`
            //   instead of freeing it.
            // The fd belongs to `self.file`, which is never replaced and is
            // closed only when the driver is dropped; an entry that is still
            // not submitted then never will be.
            match unsafe { self.try_push(&entry) } {
                Ok(true) => {}
                Ok(false) => {
                    self.files.put_back(seq);
                    return Ok(());
                }
                Err(err) => {
                    self.files.put_back(seq);
                    return Err(err);
                }
            }
            #[cfg(test)]
            {
                let ledger = self.ledger.clone();
                let probe = crate::conn::FreeProbe(Box::new(move || {
                    ledger.borrow_mut().file_freed(seq);
                }));
                self.files.set_probe(seq, probe);
            }
        }
        Ok(())
    }

    /// A file operation completed: tell the machine, unless it has stopped.
    /// The result of a `Trim` chunk is ignored.
    fn on_file(&mut self, seq: u64, res: i32) {
        let Some(op) = self.files.finish(seq) else {
            return;
        };
        if self.stopped {
            return;
        }
        self.events.push(match op {
            FileOp::Read { io, buf, .. } => Event::ReadDone {
                io,
                result: read_result(res, op_len(buf.len())).map(|()| buf),
            },
            FileOp::Write { io, buf, .. } => {
                let len = op_len(window(&buf).unwrap_or_default().len());
                Event::WriteDone {
                    io,
                    result: write_result(res, len),
                }
            }
            FileOp::Sync { io } => Event::SyncDone {
                io,
                result: sync_result(res),
            },
            FileOp::Trim { .. } => return,
        });
    }

    /// Arms one accept on the listening socket.
    fn arm_accept(&mut self) -> io::Result<()> {
        let Some(listener) = &self.listener else {
            return Ok(());
        };
        let entry = opcode::Accept::new(
            types::Fd(listener.as_raw_fd()),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
        .flags(libc::SOCK_CLOEXEC)
        .build()
        .user_data(pack(Kind::Accept, NO_CONN));
        // SAFETY: the accept passes no address buffer (both pointers are null),
        // so the kernel writes no memory of ours. The listening socket is owned
        // by `self` and closed only when the driver is dropped. By then the
        // accept has either been submitted (the kernel holds its own reference
        // to the file) or it never will be: if `Drop` stops submitting on an
        // error, entries left in the queue are never seen by the kernel, and
        // neither are those `Drop` clears from the backlog. If
        // `Drop` gives up waiting, the listener is closed while the accept may
        // still be with the kernel; that is harmless for the same reason, and
        // the accept touches no memory of ours.
        unsafe { self.push(&entry) }
    }

    /// Arms the accept again once a pause after a resource shortage is over.
    fn resume_accept(&mut self) -> io::Result<()> {
        match self.accept_paused_until {
            Some(until) if Instant::now() >= until => {
                self.accept_paused_until = None;
                self.arm_accept()
            }
            _ => Ok(()),
        }
    }

    /// Arms a receive into the free tail of a connection's read buffer.
    /// Closes the connection if no room can be made.
    fn arm_recv(&mut self, id: u64) -> io::Result<()> {
        let Some(conn) = self.conns.get_mut(&id) else {
            return Ok(());
        };
        if conn.closing
            || conn.read_closed
            || conn.recv_in_flight
            || conn.at_limit()
            || self.stopped
        {
            return Ok(());
        }
        let fd = conn.stream().as_raw_fd();
        let Some((buf, len)) = conn.recv_window() else {
            return self.close_conn(id);
        };
        conn.recv_in_flight = true;
        // The window is at most READ_BUF_MAX bytes, far below u32::MAX.
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        let entry = opcode::Recv::new(types::Fd(fd), buf, len)
            .build()
            .user_data(pack(Kind::Recv, id));
        // SAFETY: `buf..buf + len` is the free tail of the connection's read
        // buffer, a heap allocation owned by the `Conn` in `self.conns`
        // (moving the `Conn` inside the map does not move it). What keeps it
        // alive and in place until the completion is reaped:
        // - with `recv_in_flight` set, `Conn` does not read, resize, move or
        //   free that buffer; the flag is cleared only when the completion is
        //   reaped;
        // - a `Conn` (and its `fd`) leaves `self.conns` only when nothing of it
        //   is in flight (`close_conn`, `remove_if_done`; `add_conn` never
        //   replaces one);
        // - when `run` returns early, by error or panic, `self.conns` is left
        //   as it is, so the buffer lives on until the driver is dropped;
        // - `Drop` cancels every operation and waits until none is in flight
        //   before `self.conns` is dropped; if they do not all complete within
        //   `DROP_DRAIN_WAIT`, it leaks `self.conns` instead of freeing it.
        // All of this holds while the entry waits in the backlog too: the flag
        // is set, and `Drop` clears the backlog before `self.conns` goes.
        let pushed = unsafe { self.push(&entry) };
        if pushed.is_err() {
            if let Some(conn) = self.conns.get_mut(&id) {
                conn.recv_in_flight = false;
            }
        }
        pushed
    }

    /// Arms a send of a connection's pending response bytes, if any and if no
    /// send is in flight.
    fn arm_send(&mut self, id: u64) -> io::Result<()> {
        let Some(conn) = self.conns.get_mut(&id) else {
            return Ok(());
        };
        conn.flush_queued = false;
        if conn.closing {
            return Ok(());
        }
        let fd = conn.stream().as_raw_fd();
        let Some((buf, len)) = conn.send_window() else {
            return Ok(());
        };
        conn.send_in_flight = true;
        // A longer send is cut short by the kernel and continued.
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        let entry = opcode::Send::new(types::Fd(fd), buf, len)
            // A peer that went away must not kill the process with SIGPIPE.
            .flags(libc::MSG_NOSIGNAL)
            .build()
            .user_data(pack(Kind::Send, id));
        // SAFETY: `buf..buf + len` is the unsent part of the connection's write
        // buffer, a heap allocation owned by the `Conn` in `self.conns`. What
        // keeps it alive and unchanged until the completion is reaped:
        // - with `send_in_flight` set, `Conn` does not modify, resize, move or
        //   free it (new responses go to a separate buffer); the flag is
        //   cleared only when the completion is reaped;
        // - a `Conn` (and its `fd`) leaves `self.conns` only when nothing of it
        //   is in flight (`close_conn`, `remove_if_done`; `add_conn` never
        //   replaces one);
        // - when `run` returns early, by error or panic, `self.conns` is left
        //   as it is, so the buffer lives on until the driver is dropped;
        // - `Drop` cancels every operation and waits until none is in flight
        //   before `self.conns` is dropped; if they do not all complete within
        //   `DROP_DRAIN_WAIT`, it leaks `self.conns` instead of freeing it.
        // All of this holds while the entry waits in the backlog too: the flag
        // is set, and `Drop` clears the backlog before `self.conns` goes.
        let pushed = unsafe { self.push(&entry) };
        if pushed.is_err() {
            if let Some(conn) = self.conns.get_mut(&id) {
                conn.send_in_flight = false;
            }
        }
        pushed
    }

    /// Starts closing a connection: no new operation on it, the machine gets
    /// `ConnClosed`, and the `Conn` is dropped once nothing of it is in flight.
    fn close_conn(&mut self, id: u64) -> io::Result<()> {
        let Some(conn) = self.conns.get_mut(&id) else {
            return Ok(());
        };
        if conn.closing {
            return Ok(());
        }
        conn.closing = true;
        conn.flush_queued = false;
        // Wakes a receive or send still with the kernel. An error only means
        // the peer is already gone, which is what we want.
        let _ = conn.stream().shutdown(Shutdown::Both);
        self.events.push(Event::ConnClosed { conn: id });
        if conn.idle() {
            self.conns.remove(&id);
            return Ok(());
        }
        // Also cancel what is in flight, by user_data: connection ids are never
        // reused, so the cancel cannot reach another connection's operation.
        // The backlog keeps its order, so a cancel follows what it cancels.
        let in_flight = [
            (conn.recv_in_flight, Kind::Recv),
            (conn.send_in_flight, Kind::Send),
        ];
        for (_, kind) in in_flight.into_iter().filter(|(busy, _)| *busy) {
            let entry = opcode::AsyncCancel2::new(types::CancelBuilder::user_data(pack(kind, id)))
                .build()
                .user_data(pack(Kind::Cancel, id));
            // SAFETY: a cancel request points to no memory of ours and names no fd.
            unsafe { self.push(&entry)? };
        }
        Ok(())
    }

    /// Drops a closing connection once nothing of it is in flight.
    fn remove_if_done(&mut self, id: u64) {
        if self.conns.get(&id).is_some_and(|c| c.closing && c.idle()) {
            self.conns.remove(&id);
        }
    }

    /// Queues one response on a connection and marks it for the next flush.
    /// A response to a closed or closing connection is dropped.
    fn queue(&mut self, id: u64, frame: &ResponseFrame, answer: Answer) {
        let Some(conn) = self.conns.get_mut(&id) else {
            return;
        };
        if conn.closing {
            return;
        }
        conn.queue_response(frame, answer);
        if !conn.flush_queued {
            conn.flush_queued = true;
            self.to_flush.push(id);
        }
    }

    /// Takes every completion off the ring and acts on it.
    fn reap(&mut self) -> io::Result<()> {
        let mut done = std::mem::take(&mut self.completions);
        done.extend(self.ring.completion().map(|c| (c.user_data(), c.result())));
        // The kernel is done with these operations whatever happens next.
        let reaped = u64::try_from(done.len()).unwrap_or(u64::MAX);
        self.in_flight = self.in_flight.saturating_sub(reaped);
        let mut result = Ok(());
        #[cfg(test)]
        let mut noted = 0;
        for &(user_data, res) in &done {
            // Each completion is noted just before it is acted on, so the
            // ledger catches a `Conn` freed while a later completion of the
            // same batch is still unreaped.
            #[cfg(test)]
            {
                self.ledger.borrow_mut().returned(user_data);
                noted += 1;
            }
            result = self.complete(user_data, res);
            if result.is_err() {
                break;
            }
        }
        #[cfg(test)]
        for &(user_data, _) in &done[noted..] {
            self.ledger.borrow_mut().returned(user_data);
        }
        done.clear();
        self.completions = done;
        result
    }

    /// Acts on one completion.
    fn complete(&mut self, user_data: u64, res: i32) -> io::Result<()> {
        match unpack(user_data) {
            Some((Kind::Accept, _)) if self.stopped => {
                if res >= 0 {
                    // SAFETY: a non-negative accept result is a new socket fd
                    // that nothing else owns; dropping the `TcpStream` closes
                    // it exactly once.
                    drop(unsafe { TcpStream::from_raw_fd(res) });
                }
                Ok(())
            }
            Some((Kind::Accept, _)) => {
                if res >= 0 {
                    self.add_conn(res)?;
                } else if is_resource_shortage(res) {
                    // Accepting again now would fail at once and spin the loop.
                    self.accept_paused_until = Some(Instant::now() + IDLE_WAIT);
                    return Ok(());
                }
                // Other errors concern one connection only (for example
                // ECONNABORTED): accept the next at once.
                self.arm_accept()
            }
            Some((Kind::Recv, id)) => self.on_recv(id, res),
            Some((Kind::Send, id)) => self.on_send(id, res),
            Some((Kind::Read | Kind::Write | Kind::Sync | Kind::Trim, seq)) => {
                self.on_file(seq, res);
                Ok(())
            }
            Some((Kind::Wake, _)) => {
                self.wake_in_flight = false;
                self.wake_fired = true;
                Ok(())
            }
            Some((Kind::Cancel, _)) | None => Ok(()),
        }
    }

    /// Takes ownership of an accepted socket and arms its first receive.
    fn add_conn(&mut self, fd: i32) -> io::Result<()> {
        // SAFETY: a non-negative accept result is a new socket fd that nothing
        // else owns; the `TcpStream` takes ownership and closes it exactly once.
        let stream = unsafe { TcpStream::from_raw_fd(fd) };
        // Replies are small and often pipelined: do not hold them back.
        let _ = stream.set_nodelay(true);
        // Never replace a live `Conn`: dropping one with an operation in flight
        // would free a buffer the kernel still writes to. Ids are unique until
        // the counter wraps after 2^56 connections; skip any still in use then.
        let mut id = self.next_conn;
        while self.conns.contains_key(&id) {
            id = next_conn_id(id);
        }
        self.next_conn = next_conn_id(id);
        #[allow(unused_mut)]
        let mut conn = Conn::new(stream);
        #[cfg(test)]
        {
            let ledger = self.ledger.clone();
            conn.probe = Some(crate::conn::FreeProbe(Box::new(move || {
                ledger.borrow_mut().freed(id);
            })));
        }
        self.conns.insert(id, conn);
        self.arm_recv(id)
    }

    /// A receive completed: cut the whole frames, then receive again.
    fn on_recv(&mut self, id: u64, res: i32) -> io::Result<()> {
        let Some(conn) = self.conns.get_mut(&id) else {
            return Ok(());
        };
        conn.recv_in_flight = false;
        if conn.closing {
            self.remove_if_done(id);
            return Ok(());
        }
        if self.stopped {
            // The machine takes no more requests: leave the bytes unread.
            return Ok(());
        }
        if is_retry(res) {
            return self.arm_recv(id);
        }
        if res == 0 {
            // The peer shut down its sending side. Read no more (a partial
            // frame left in the buffer can never complete), but write every
            // reply it is still owed before closing.
            conn.read_closed = true;
            return self.close_if_drained(id);
        }
        // A receive error ends the connection.
        let Some(n) = usize::try_from(res).ok().filter(|&n| n > 0) else {
            return self.close_conn(id);
        };
        if !conn.on_recv(n) {
            return self.close_conn(id);
        }
        self.take_frames(id)
    }

    /// Cuts whole frames off a connection's received bytes while it is below
    /// the limit on unanswered requests, then arms a receive if it still is.
    /// At the limit the rest stays in the buffer and the connection is not
    /// read; [`Driver::on_send`] resumes it once a response is written.
    fn take_frames(&mut self, id: u64) -> io::Result<()> {
        loop {
            let Some(conn) = self.conns.get_mut(&id) else {
                return Ok(());
            };
            if conn.closing || conn.recv_in_flight || self.stopped {
                return Ok(());
            }
            if conn.at_limit() {
                return Ok(());
            }
            match conn.next_frame() {
                Parsed::NeedMore => break,
                Parsed::Fatal => return self.close_conn(id),
                Parsed::Frame {
                    frame: Ok(frame), ..
                } => {
                    let req_id = frame.req_id;
                    match op_of(frame) {
                        Some(op) => {
                            conn.request_to_machine();
                            self.events.push(Event::Request {
                                conn: id,
                                req_id,
                                op,
                            });
                        }
                        None => {
                            let hello = ResponseFrame {
                                status: Status::Ok,
                                req_id,
                                payload: self.hello_payload.clone(),
                            };
                            self.queue(id, &hello, Answer::Driver);
                        }
                    }
                }
                Parsed::Frame {
                    frame: Err((req_id, status)),
                    ..
                } => {
                    let error = ResponseFrame {
                        status,
                        req_id,
                        payload: Vec::new(),
                    };
                    self.queue(id, &error, Answer::Driver);
                }
            }
        }
        self.arm_recv(id)
    }

    /// A send completed: record the bytes written, send the rest later, and
    /// resume a connection paused at the limit if the send answered a request.
    fn on_send(&mut self, id: u64, res: i32) -> io::Result<()> {
        let Some(conn) = self.conns.get_mut(&id) else {
            return Ok(());
        };
        conn.send_in_flight = false;
        if conn.closing {
            self.remove_if_done(id);
            return Ok(());
        }
        if !is_retry(res) {
            // A send of a non-empty window never writes 0 bytes; treat it, and
            // any error, as the end of the connection.
            let Some(n) = usize::try_from(res).ok().filter(|&n| n > 0) else {
                return self.close_conn(id);
            };
            if !conn.on_send(n) {
                return self.close_conn(id);
            }
        }
        if conn.has_unsent() && !conn.flush_queued {
            conn.flush_queued = true;
            self.to_flush.push(id);
        }
        // A connection that is still read from, not being read now, and below
        // the limit was paused at it: its buffered frames come first, then a
        // new receive. A half-closed one is never read again.
        if !conn.read_closed && !conn.recv_in_flight && !conn.at_limit() {
            self.take_frames(id)?;
        }
        self.close_if_drained(id)
    }

    /// Closes a half-closed connection once every reply it is owed has been
    /// written to the socket.
    fn close_if_drained(&mut self, id: u64) -> io::Result<()> {
        if self
            .conns
            .get(&id)
            .is_some_and(|c| !c.closing && c.drained())
        {
            return self.close_conn(id);
        }
        Ok(())
    }

    /// Carries out the actions of this batch in emitted order. File actions are
    /// queued; [`Driver::submit_files`] submits them.
    fn perform_actions(
        &mut self,
        on_reply: &mut Option<&mut dyn FnMut(u64, u32, Response)>,
    ) -> io::Result<()> {
        let mut actions = std::mem::take(&mut self.actions);
        let mut result = Ok(());
        let has_file = self.file.is_some();
        for action in actions.drain(..) {
            match action {
                Action::Reply { conn, req_id, resp } => {
                    if let Some(cb) = on_reply.as_deref_mut() {
                        cb(conn, req_id, resp);
                    } else {
                        self.queue(conn, &response_frame(req_id, resp), Answer::Machine);
                    }
                }
                Action::WakeAt { mono_ns } => {
                    self.wakes.insert(mono_ns);
                }
                Action::Stopped => self.stopped = true,
                Action::Fatal { reason } => result = Err(fatal(&reason)),
                Action::Read { .. } if !has_file => result = Err(unsupported("Read")),
                Action::Write { .. } if !has_file => result = Err(unsupported("Write")),
                Action::Sync { .. } if !has_file => result = Err(unsupported("Sync")),
                Action::Trim { .. } if !has_file => result = Err(unsupported("Trim")),
                Action::Read { io, offset, len } => result = self.files.read(io, offset, len),
                Action::Write { io, offset, buf } => result = self.files.write(io, offset, buf),
                Action::Sync { io } => result = self.files.sync(io),
                Action::Trim { offset, len } => result = self.files.trim(offset, len),
            }
            if result.is_err() {
                break;
            }
        }
        actions.clear();
        self.actions = actions;
        result
    }

    /// Arms a send on every connection with response bytes waiting.
    fn flush(&mut self) -> io::Result<()> {
        let mut ids = std::mem::take(&mut self.to_flush);
        let mut result = Ok(());
        for &id in &ids {
            result = self.arm_send(id);
            if result.is_err() {
                break;
            }
        }
        ids.clear();
        self.to_flush = ids;
        result
    }
}

impl<M: Machine> Drop for Driver<M> {
    /// Closes every connection and forgets the operations not pushed to the
    /// ring (the backlog and the waiting file operations): they have no
    /// completion to wait for.
    /// Before any buffer is freed, waits for the kernel to finish or cancel
    /// every operation in flight; if it does not within `DROP_DRAIN_WAIT`,
    /// leaks the connections and the file operations rather than free memory
    /// the kernel may still write to.
    fn drop(&mut self) {
        #[cfg(test)]
        let (in_flight_at_start, files_at_start) = (self.in_flight, self.files.in_kernel());
        self.files.drop_waiting();
        self.backlog.clear();
        for conn in self.conns.values() {
            let _ = conn.stream().shutdown(Shutdown::Both);
        }
        if self.in_flight > 0 {
            let entry = opcode::AsyncCancel2::new(types::CancelBuilder::any())
                .build()
                .user_data(pack(Kind::Cancel, NO_CONN));
            // If it lands in the backlog, the loop below tries it again.
            // SAFETY: a cancel request points to no memory of ours and names no fd.
            let _ = unsafe { self.push(&entry) };
        }
        let deadline = Instant::now() + DROP_DRAIN_WAIT;
        while self.in_flight > 0 && Instant::now() < deadline {
            if self.push_backlog().is_err() || self.wait(DROP_DRAIN_STEP).is_err() {
                break;
            }
            let mut reaped: u64 = 0;
            for cqe in self.ring.completion() {
                reaped += 1;
                #[cfg(test)]
                self.ledger.borrow_mut().returned(cqe.user_data());
                if cqe.result() >= 0 && matches!(unpack(cqe.user_data()), Some((Kind::Accept, _))) {
                    // SAFETY: a non-negative accept result is a new socket fd
                    // that nothing else owns; dropping the `TcpStream` closes
                    // it exactly once.
                    drop(unsafe { TcpStream::from_raw_fd(cqe.result()) });
                }
            }
            self.in_flight = self.in_flight.saturating_sub(reaped);
        }
        let leak = self.in_flight > 0;
        #[cfg(test)]
        self.drop_record.set(Some(DropRecord {
            in_flight_at_start,
            files_at_start,
            in_flight_at_release: self.in_flight,
            leaked: leak,
        }));
        if leak {
            std::mem::forget(std::mem::take(&mut self.conns));
            std::mem::forget(std::mem::take(&mut self.files));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emberkv_core::types::{Class, Time};

    // Action::Reply is turned into a ResponseFrame by the status table of
    // docs/protocol.md section 3.
    #[test]
    fn every_response_maps_to_its_status_and_payload() {
        let table: [(Response, Status, &[u8]); 11] = [
            (Response::Ok, Status::Ok, b""),
            (Response::Value(b"v".to_vec()), Status::Ok, b"v"),
            (Response::NotFound, Status::NotFound, b""),
            (Response::Stats("a=1\n".to_string()), Status::Ok, b"a=1\n"),
            (Response::ErrFull, Status::ErrFull, b""),
            (Response::ErrTooLarge, Status::ErrTooLarge, b""),
            (Response::ErrBadRequest, Status::ErrBadRequest, b""),
            (Response::ErrWrongShard, Status::ErrWrongShard, b""),
            (Response::ErrCorrupt, Status::ErrCorrupt, b""),
            (Response::ErrShuttingDown, Status::ErrShuttingDown, b""),
            (Response::ErrNotReady, Status::ErrNotReady, b""),
        ];
        for (resp, status, payload) in table {
            let frame = response_frame(0xDEAD_BEEF, resp.clone());
            assert_eq!(frame.status, status, "{resp:?}");
            assert_eq!(frame.req_id, 0xDEAD_BEEF);
            assert_eq!(frame.payload, payload, "{resp:?}");
        }
    }

    #[test]
    fn request_frames_map_to_ops_and_hello_to_none() {
        let frame = |opcode| RequestFrame {
            opcode,
            class: Class::Durable,
            req_id: 5,
            ttl_s: 77,
            key: b"key".to_vec(),
            value: b"value".to_vec(),
        };
        assert_eq!(
            op_of(frame(Opcode::Get)),
            Some(Op::Get {
                class: Class::Durable,
                key: b"key".to_vec()
            })
        );
        assert_eq!(
            op_of(frame(Opcode::Put)),
            Some(Op::Put {
                class: Class::Durable,
                key: b"key".to_vec(),
                value: b"value".to_vec(),
                ttl_s: 77
            })
        );
        assert_eq!(
            op_of(frame(Opcode::Delete)),
            Some(Op::Delete {
                class: Class::Durable,
                key: b"key".to_vec()
            })
        );
        assert_eq!(op_of(frame(Opcode::Stats)), Some(Op::Stats));
        assert_eq!(op_of(frame(Opcode::Hello)), None);
    }

    #[test]
    fn user_data_roundtrips_and_kinds_are_distinct() {
        for kind in Kind::ALL {
            for id in [NO_CONN, FIRST_CONN_ID, 12345, ID_MASK] {
                assert_eq!(unpack(pack(kind, id)), Some((kind, id)));
            }
        }
        let codes: Vec<u8> = Kind::ALL.iter().map(|k| *k as u8).collect();
        for (i, a) in codes.iter().enumerate() {
            assert!(!codes[i + 1..].contains(a), "duplicate kind code {a}");
        }
        // Kind code 0 (an all-zero user_data) and unknown codes are not ours.
        assert_eq!(unpack(0), None);
        assert_eq!(unpack(0xFF << KIND_SHIFT), None);
    }

    #[test]
    fn connection_ids_are_never_zero_and_wrap_inside_the_mask() {
        assert_eq!(next_conn_id(FIRST_CONN_ID), FIRST_CONN_ID + 1);
        assert_eq!(next_conn_id(ID_MASK - 1), ID_MASK);
        assert_eq!(next_conn_id(ID_MASK), FIRST_CONN_ID);
        assert_ne!(FIRST_CONN_ID, NO_CONN);
    }

    #[test]
    fn ring_falls_back_when_the_flags_are_refused() {
        let refused = || Err::<u8, _>(io::Error::from_raw_os_error(libc::EINVAL));
        assert_eq!(open_ring_with(|| Ok(1u8), || Ok(2)).unwrap(), (1, true));
        assert_eq!(open_ring_with(refused, || Ok(2)).unwrap(), (2, false));
        let err = open_ring_with(refused, || {
            Err::<u8, _>(io::Error::from_raw_os_error(libc::ENOMEM))
        })
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOMEM));
        // The plain way is not tried when the flagged one works.
        let (_, flagged) = open_ring_with(|| Ok(1u8), || panic!("plain ring opened")).unwrap();
        assert!(flagged);
    }

    /// A machine that does nothing.
    struct Idle;
    impl Machine for Idle {
        fn handle(&mut self, _: Time, _: Event, _: &mut Vec<Action>) {}
        fn tick(&mut self, _: Time, _: &mut Vec<Action>) {}
        fn check_invariants(&self, _: &dyn emberkv_core::api::DiskView) -> Result<(), String> {
            Ok(())
        }
        fn phase(&self) -> emberkv_core::api::Phase {
            emberkv_core::api::Phase::Ready
        }
    }

    fn hello() -> Hello {
        Hello {
            proto_ver: emberkv_proto::PROTO_VER,
            shard_id: 0,
            nshards: 1,
            hash_seed: 0,
            key_max: 255,
            val_max: 8192,
        }
    }

    // D-5 requires kernel 6.1 or later, which accepts both flags: the real ring
    // must come up with them on.
    #[test]
    fn real_ring_has_both_flags_on_a_supported_kernel() {
        let (ring, flags_on) = open_ring().expect("ring");
        assert!(flags_on);
        assert!(ring.params().is_setup_single_issuer());
        assert!(ring.params().is_feature_ext_arg());
        let addr = "127.0.0.1:0".parse().expect("addr");
        let driver = Driver::new(Idle, addr, hello()).expect("driver");
        assert!(driver.ring.params().is_setup_single_issuer());
        assert_ne!(driver.local_addr().port(), 0);
    }

    #[test]
    fn scale_wall_zero_and_one_change_nothing() {
        let now = Time {
            mono_ns: 5_000_000_000,
            wall_s: 1_000,
        };
        for scale in [0, 1] {
            assert_eq!(scale_wall(now, 1, 7, scale), now);
        }
    }

    #[test]
    fn scale_wall_60_after_one_and_a_half_seconds_adds_90() {
        let start = 2_000_000_000;
        let now = Time {
            mono_ns: start + 1_500_000_000,
            wall_s: 1,
        };
        let t = scale_wall(now, start, 1_000, 60);
        assert_eq!(t.wall_s, 1_090);
        assert_eq!(t.mono_ns, now.mono_ns);
        // No steps of `scale` seconds: 0.5 s adds 30, 0.51 s adds 30 (floor).
        let half = Time {
            mono_ns: start + 510_000_000,
            wall_s: 0,
        };
        assert_eq!(scale_wall(half, start, 1_000, 60).wall_s, 1_030);
    }

    #[test]
    fn scale_wall_does_not_overflow_at_the_limits() {
        let now = Time {
            mono_ns: u64::MAX,
            wall_s: 0,
        };
        let t = scale_wall(now, 0, u32::MAX, u32::MAX);
        assert_eq!(t.wall_s, u32::MAX);
        assert_eq!(t.mono_ns, u64::MAX);
        assert_eq!(scale_wall(now, 0, 0, u32::MAX).wall_s, u32::MAX);
        // A clock before the start does not underflow.
        let early = Time {
            mono_ns: 1,
            wall_s: 5,
        };
        assert_eq!(scale_wall(early, 10, 77, 60).wall_s, 77);
        let max_scale_small = Time {
            mono_ns: 1_000_000_000,
            wall_s: 0,
        };
        assert_eq!(scale_wall(max_scale_small, 0, 0, u32::MAX).wall_s, u32::MAX);
    }

    // The wait ends by the earliest pending WakeAt, never later than the idle
    // wait, and at once for a deadline already passed.
    #[test]
    fn wait_time_is_capped_by_the_pending_deadline() {
        assert_eq!(wait_time(1_000, None), IDLE_WAIT);
        assert_eq!(wait_time(1_000, Some(6_000)), Duration::from_nanos(5_000));
        assert_eq!(wait_time(1_000, Some(1_000)), Duration::ZERO);
        assert_eq!(wait_time(1_000, Some(0)), Duration::ZERO);
        let far = 1_000 + u64::try_from(IDLE_WAIT.as_nanos()).expect("ns") + 1;
        assert_eq!(wait_time(1_000, Some(far)), IDLE_WAIT);
        assert_eq!(wait_time(0, Some(u64::MAX)), IDLE_WAIT);
    }

    #[test]
    fn fatal_error_holds_the_reason() {
        let err = fatal("INV-3: broken");
        assert!(err.to_string().contains("INV-3: broken"), "{err}");
    }

    /// One turn of the loop without the machine; returns how many operations
    /// completed.
    fn turn(d: &mut Driver<Idle>) -> usize {
        d.wait(IDLE_WAIT).expect("wait");
        let completed = d.ring.completion().len();
        d.reap().expect("reap");
        d.flush().expect("flush");
        completed
    }

    /// Reply bytes larger than loopback socket buffers can hold.
    const BLOCKING_REPLY_LEN: usize = 64 << 20;
    /// Longest a white-box scenario may take.
    const SCENARIO_TIMEOUT: Duration = Duration::from_secs(5);

    /// The ledger's findings once every `Conn` is gone: the ids freed, and
    /// those freed while one of their operations was still with the kernel.
    fn freed(ledger: &std::rc::Rc<std::cell::RefCell<Ledger>>) -> (Vec<u64>, Vec<u64>) {
        let ledger = ledger.borrow();
        (ledger.freed.clone(), ledger.freed_too_early.clone())
    }

    /// A driver with one connection whose peer reads nothing and whose send is
    /// blocked on the full socket. Returns the driver, the peer and the
    /// connection id.
    fn driver_with_blocked_send() -> (Driver<Idle>, TcpStream, u64) {
        // Built before any deadline starts, so a slow allocation on a loaded
        // machine does not count against it.
        let huge = ResponseFrame {
            status: Status::Ok,
            req_id: 1,
            payload: vec![0; BLOCKING_REPLY_LEN],
        };
        let addr = "127.0.0.1:0".parse().expect("addr");
        let mut d = Driver::new(Idle, addr, hello()).expect("driver");
        let peer = TcpStream::connect(d.local_addr()).expect("connect");
        let deadline = Instant::now() + SCENARIO_TIMEOUT;
        while d.conns.is_empty() {
            assert!(Instant::now() < deadline, "connection never accepted");
            turn(&mut d);
        }
        let id = *d.conns.keys().next().expect("conn");
        d.queue(id, &huge, Answer::Driver);
        drop(huge);
        // Turn until the send is with the kernel and a whole wait passes
        // without any completion: the send is blocked on the full socket.
        loop {
            assert!(Instant::now() < deadline, "send never blocked");
            let done = turn(&mut d);
            if done == 0 && d.conns[&id].send_in_flight {
                break;
            }
        }
        (d, peer, id)
    }

    // Closing a connection whose send is blocked (the peer reads nothing and
    // stays connected) still frees it: the shutdown and the cancel end the send,
    // so the `Conn` is dropped without any help from the peer, and only once
    // both its receive and its send have completed.
    #[test]
    fn closed_connection_with_a_blocked_send_is_dropped() {
        let (mut d, peer, id) = driver_with_blocked_send();
        assert!(d.conns[&id].recv_in_flight && d.conns[&id].send_in_flight);
        let deadline = Instant::now() + SCENARIO_TIMEOUT;
        d.close_conn(id).expect("close");
        assert!(d
            .events
            .iter()
            .any(|e| matches!(e, Event::ConnClosed { conn } if *conn == id)));
        while d.conns.contains_key(&id) {
            assert!(Instant::now() < deadline, "closed connection never dropped");
            turn(&mut d);
        }
        assert_eq!(d.in_flight, 1, "only the accept is left");
        assert_eq!(freed(&d.ledger), (vec![id], vec![]));
        drop(peer);
    }

    // Dropping the driver while a receive and a blocked send are with the
    // kernel waits for every operation to complete (or be cancelled) before
    // the connection buffers are let go, and does not need to leak them.
    #[test]
    fn drop_waits_for_operations_in_flight_before_freeing_buffers() {
        let (d, peer, id) = driver_with_blocked_send();
        assert!(d.conns[&id].recv_in_flight && d.conns[&id].send_in_flight);
        // The accept, the receive and the send.
        assert_eq!(d.in_flight, 3);
        let record = d.drop_record.clone();
        let ledger = d.ledger.clone();
        let started = Instant::now();
        drop(d);
        assert!(started.elapsed() < DROP_DRAIN_WAIT, "drop gave up waiting");
        assert_eq!(
            record.get(),
            Some(DropRecord {
                in_flight_at_start: 3,
                files_at_start: 0,
                in_flight_at_release: 0,
                leaked: false,
            })
        );
        assert_eq!(freed(&ledger), (vec![id], vec![]));
        drop(peer);
    }

    // If an operation never completes within DROP_DRAIN_WAIT, Drop leaks the
    // connections instead of freeing buffers the kernel may still use. The
    // never-completing operation is faked by counting one more than was pushed.
    #[test]
    fn drop_leaks_buffers_when_an_operation_never_completes() {
        let (mut d, peer, _id) = driver_with_blocked_send();
        d.in_flight += 1;
        let record = d.drop_record.clone();
        let ledger = d.ledger.clone();
        let started = Instant::now();
        drop(d);
        assert!(
            started.elapsed() >= DROP_DRAIN_WAIT,
            "drop stopped waiting early"
        );
        assert_eq!(
            record.get(),
            Some(DropRecord {
                in_flight_at_start: 4,
                files_at_start: 0,
                in_flight_at_release: 1,
                leaked: true,
            })
        );
        assert_eq!(freed(&ledger), (vec![], vec![]), "a Conn was freed");
        drop(peer);
    }

    // The white-box side of acceptance 8: with 64 connections each holding a
    // receive in flight, Drop waits for all 64 (and the accept) to finish
    // before the buffers go; the peers' later writes find a closed connection.
    #[test]
    fn drop_with_64_receives_in_flight_waits_for_all_of_them() {
        use std::io::{Read, Write};
        const CONNS: usize = 64;
        let addr = "127.0.0.1:0".parse().expect("addr");
        let mut d = Driver::new(Idle, addr, hello()).expect("driver");
        let mut peers: Vec<TcpStream> = (0..CONNS)
            .map(|_| TcpStream::connect(d.local_addr()).expect("connect"))
            .collect();
        let deadline = Instant::now() + SCENARIO_TIMEOUT;
        while d.conns.len() < CONNS {
            assert!(Instant::now() < deadline, "connections never accepted");
            turn(&mut d);
        }
        // Submit the last receives to the kernel.
        turn(&mut d);
        assert!(d.conns.values().all(|c| c.recv_in_flight));
        let expected_in_flight = u64::try_from(CONNS).expect("count") + 1;
        assert_eq!(d.in_flight, expected_in_flight);
        let record = d.drop_record.clone();
        let ledger = d.ledger.clone();
        drop(d);
        assert_eq!(
            record.get(),
            Some(DropRecord {
                in_flight_at_start: expected_in_flight,
                files_at_start: 0,
                in_flight_at_release: 0,
                leaked: false,
            })
        );
        let (freed_ids, too_early) = freed(&ledger);
        assert_eq!(freed_ids.len(), CONNS);
        assert_eq!(too_early, Vec::<u64>::new());
        for peer in &mut peers {
            let _ = peer.write_all(b"more data after the drop");
            peer.set_read_timeout(Some(SCENARIO_TIMEOUT))
                .expect("timeout");
            let mut byte = [0u8; 1];
            match peer.read(&mut byte) {
                Ok(0) => {}
                Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {}
                other => panic!("expected a close, got {other:?}"),
            }
        }
    }

    // The listening socket has SO_REUSEADDR (docs/architecture.md section 16).
    #[test]
    fn listener_has_so_reuseaddr() {
        let addr = "127.0.0.1:0".parse().expect("addr");
        let d = Driver::new(Idle, addr, hello()).expect("driver");
        let mut on: libc::c_int = 0;
        let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>()).expect("len");
        // SAFETY: `on` and `len` live for the whole call, `len` is the size of
        // `on`, and the listener's fd is open for as long as `d` lives.
        let rc = unsafe {
            libc::getsockopt(
                d.listener.as_ref().expect("listener").as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                std::ptr::addr_of_mut!(on).cast::<libc::c_void>(),
                &mut len,
            )
        };
        assert_eq!(rc, 0, "getsockopt: {}", io::Error::last_os_error());
        assert_ne!(on, 0);
    }

    #[test]
    fn only_fd_and_memory_shortages_pause_the_accept() {
        for errno in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
            assert!(is_resource_shortage(-errno), "errno {errno}");
        }
        for errno in [libc::ECONNABORTED, libc::EINTR, libc::EAGAIN, libc::EPERM] {
            assert!(!is_resource_shortage(-errno), "errno {errno}");
        }
        assert!(!is_resource_shortage(0));
        assert!(!is_resource_shortage(5));
    }

    // A signal arriving while the ring waits or submits (EINTR) is not an
    // error (docs/architecture.md section 16); other failures still are.
    #[test]
    fn eintr_from_the_ring_is_not_an_error() {
        let eintr = io::Error::from_raw_os_error(libc::EINTR);
        assert!(is_interrupted(&eintr));
        assert!(is_transient_enter_error(&eintr));
        for errno in [libc::ETIME, libc::EBUSY, libc::EAGAIN] {
            let err = io::Error::from_raw_os_error(errno);
            assert!(is_transient_enter_error(&err), "errno {errno}");
            assert!(!is_interrupted(&err), "errno {errno}");
        }
        for errno in [libc::EBADF, libc::EFAULT, libc::EINVAL, libc::ENXIO] {
            let err = io::Error::from_raw_os_error(errno);
            assert!(!is_transient_enter_error(&err), "errno {errno}");
            assert!(!is_interrupted(&err), "errno {errno}");
        }
    }

    // A send the kernel gave up is sent again; it does not end the connection.
    #[test]
    fn interrupted_or_cancelled_send_keeps_the_connection() {
        let addr = "127.0.0.1:0".parse().expect("addr");
        let mut d = Driver::new(Idle, addr, hello()).expect("driver");
        let _peer = TcpStream::connect(d.local_addr()).expect("connect");
        let deadline = Instant::now() + SCENARIO_TIMEOUT;
        while d.conns.is_empty() {
            assert!(Instant::now() < deadline, "connection never accepted");
            turn(&mut d);
        }
        let id = *d.conns.keys().next().expect("conn");
        for errno in [libc::EAGAIN, libc::EINTR, libc::ECANCELED] {
            d.on_send(id, -errno).expect("on_send");
            assert!(!d.conns[&id].closing, "errno {errno}");
        }
        d.on_send(id, -libc::EPIPE).expect("on_send");
        assert!(d.conns.get(&id).is_none_or(|c| c.closing));
    }

    // An accept that completes when the driver is dropped, before any turn has
    // taken the connection over, must not leave its client connected.
    #[test]
    fn drop_closes_a_connection_accepted_but_not_taken_over() {
        use std::io::Read;
        for round in 0..20 {
            let addr = "127.0.0.1:0".parse().expect("addr");
            let d = Driver::new(Idle, addr, hello()).expect("driver");
            let mut peer = TcpStream::connect(d.local_addr()).expect("connect");
            drop(d);
            peer.set_read_timeout(Some(SCENARIO_TIMEOUT))
                .expect("timeout");
            match peer.read(&mut [0; 1]) {
                Ok(n) => assert_eq!(n, 0, "round {round}"),
                Err(err) => assert_eq!(
                    err.kind(),
                    io::ErrorKind::ConnectionReset,
                    "round {round}: {err}"
                ),
            }
        }
    }

    // Timers make the loop turn more often, but the accept stays paused until
    // its deadline however often the loop asks to resume it.
    #[test]
    fn frequent_turns_do_not_shorten_the_accept_pause() {
        let addr = "127.0.0.1:0".parse().expect("addr");
        let mut d = Driver::new(Idle, addr, hello()).expect("driver");
        let until = Instant::now() + IDLE_WAIT;
        d.accept_paused_until = Some(until);
        let accepts_before = d.in_flight;
        while d.accept_paused_until.is_some() {
            d.resume_accept().expect("resume");
            if d.accept_paused_until.is_some() {
                assert_eq!(d.in_flight, accepts_before, "accept armed early");
                // A 1 ms timer, as a busy machine would set.
                d.wait(wait_time(0, Some(1_000_000))).expect("wait");
            }
        }
        assert!(
            Instant::now() >= until,
            "accept resumed before its deadline"
        );
        assert_eq!(d.in_flight, accepts_before + 1);
    }

    // -----------------------------------------------------------------------
    // File I/O (T-4.5)
    // -----------------------------------------------------------------------

    use crate::file::{FILE_OPS_MAX, TRIM_CHUNK, TRIM_OPS_MAX};
    use emberkv_buf::AlignedBuf;
    use emberkv_core::api::{IoBuf, IoError, IoId};
    use emberkv_core::consts::BLOCK;
    use std::os::unix::fs::FileExt;
    use std::path::PathBuf;
    use std::rc::Rc;

    const MIB: u32 = 1 << 20;

    /// A file in a directory of its own, removed when dropped.
    struct TestFile {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TestFile {
        /// A file of `len` allocated bytes, next to the test program: on the
        /// file system of cargo's target directory, like the integration tests
        /// (unit tests are not told `CARGO_TARGET_TMPDIR`).
        fn new(len: u64) -> TestFile {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let exe = std::env::current_exe().expect("test program");
            let dir = exe.with_file_name(format!("emberkv-driver-{}-{n}", std::process::id()));
            std::fs::create_dir(&dir).expect("test directory");
            let path = dir.join("shard.dat");
            let file = File::create(&path).expect("create");
            if len > 0 {
                sys::allocate(&file, len).expect("allocate");
            }
            TestFile { dir, path }
        }

        fn open(&self) -> File {
            sys::open_shard_file(&self.path, true).expect("open")
        }
    }

    impl Drop for TestFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn file_driver<M: Machine>(file: File, machine: M, first: Vec<Action>) -> Driver<M> {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        Driver::with_file(listener, hello(), file, |_, out| {
            out.extend(first);
            machine
        })
        .expect("with_file")
    }

    fn write_of(io: u64, offset: u64, len: u32, byte: u8) -> Action {
        let mut buf = AlignedBuf::zeroed(len as usize).expect("buffer");
        buf.as_mut_slice().fill(byte);
        let buf = IoBuf::Owned(buf);
        Action::Write {
            io: IoId(io),
            offset,
            buf,
        }
    }

    fn read_of(io: u64, offset: u64, len: u32) -> Action {
        Action::Read {
            io: IoId(io),
            offset,
            len,
        }
    }

    fn kinds_pushed<M: Machine>(d: &Driver<M>) -> Vec<Kind> {
        let ledger = d.ledger.borrow();
        ledger.files_pushed.iter().map(|&(kind, _)| kind).collect()
    }

    /// Turns the loop (submitting files after each reap, as `run` does) until
    /// `n` events have come.
    fn turn_until_events(d: &mut Driver<Idle>, n: usize) {
        let deadline = Instant::now() + SCENARIO_TIMEOUT;
        while d.events.len() < n {
            assert!(
                Instant::now() < deadline,
                "{} of {n} events",
                d.events.len()
            );
            turn(d);
            d.submit_files().expect("submit");
        }
    }

    // Criterion 2: the ring gets the operations in the order of the actions.
    #[test]
    fn c2_file_operations_are_pushed_in_action_order() {
        let f = TestFile::new(u64::from(MIB));
        let sync = |io| Action::Sync { io: IoId(io) };
        let mut d = file_driver(
            f.open(),
            Idle,
            vec![
                write_of(9, 0, BLOCK, 1),
                sync(3),
                read_of(8, 0, BLOCK),
                write_of(1, u64::from(BLOCK), BLOCK, 2),
                sync(2),
            ],
        );
        use Kind::{Read, Sync, Write};
        assert_eq!(kinds_pushed(&d), [Write, Sync, Read, Write, Sync]);
        let seqs: Vec<u64> = d.ledger.borrow().files_pushed.iter().map(|p| p.1).collect();
        assert_eq!(seqs, [0, 1, 2, 3, 4]);
        turn_until_events(&mut d, 5);
        assert_eq!(d.files.in_kernel(), 0);
        assert_eq!(d.ledger.borrow().files_freed.len(), 5);
        assert_eq!(d.ledger.borrow().files_freed_too_early, Vec::<u64>::new());
    }

    // The kernel never has more than the limits, and the rest follows.
    #[test]
    fn c5_no_more_than_the_limits_are_with_the_kernel() {
        const READS: usize = 3 * FILE_OPS_MAX;
        let f = TestFile::new(u64::from(MIB));
        let mut first: Vec<Action> = (0..READS as u64).map(|i| read_of(i, 0, BLOCK)).collect();
        first.push(Action::Trim {
            offset: 0,
            len: (TRIM_OPS_MAX as u64 + 2) * TRIM_CHUNK,
        });
        let mut d = file_driver(f.open(), Idle, first);
        assert_eq!(d.files.in_kernel(), FILE_OPS_MAX + TRIM_OPS_MAX);
        assert_eq!(d.files.waiting(), (READS - FILE_OPS_MAX, 0, 2));
        turn_until_events(&mut d, READS);
        // The reads can all end before the first `Trim`s do.
        let deadline = Instant::now() + SCENARIO_TIMEOUT;
        while d.files.waiting() != (0, 0, 0) {
            assert!(Instant::now() < deadline, "{:?} left", d.files.waiting());
            turn(&mut d);
            d.submit_files().expect("submit");
        }
    }

    // Criterion 6: a write into a range being trimmed reaches the ring only
    // after the Trim's completion was reaped, whatever its result.
    #[test]
    fn c6_write_is_pushed_after_the_trim_it_touches() {
        let f = TestFile::new(TRIM_CHUNK);
        let at = TRIM_CHUNK / 2;
        let trim = || Action::Trim {
            offset: 0,
            len: TRIM_CHUNK,
        };
        let mut d = file_driver(f.open(), Idle, vec![trim(), write_of(1, at, BLOCK, 7)]);
        assert_eq!(kinds_pushed(&d), [Kind::Trim]);
        assert_eq!(d.files.waiting(), (0, 1, 0));
        turn_until_events(&mut d, 1);
        assert_eq!(kinds_pushed(&d), [Kind::Trim, Kind::Write]);
        assert!(matches!(
            d.events[..],
            [Event::WriteDone {
                io: IoId(1),
                result: Ok(())
            }]
        ));
        let mut block = vec![0; BLOCK as usize];
        File::open(&f.path)
            .expect("open")
            .read_exact_at(&mut block, at)
            .expect("read");
        assert!(block.iter().all(|&b| b == 7));

        // A failed Trim, made up here: no event, and the write goes on.
        d.events.clear();
        d.files.trim(0, TRIM_CHUNK).expect("trim");
        let (seq, _) = d.files.start_next().expect("trim");
        d.actions.push(write_of(2, at, BLOCK, 8));
        d.perform_actions(&mut None).expect("actions");
        d.submit_files().expect("submit");
        assert_eq!(d.files.waiting(), (0, 1, 0));
        d.complete(pack(Kind::Trim, seq), -libc::EOPNOTSUPP)
            .expect("a failed Trim is not an error");
        assert!(d.events.is_empty());
        d.submit_files().expect("submit");
        turn_until_events(&mut d, 1);
        assert!(matches!(
            d.events[..],
            [Event::WriteDone { io: IoId(2), .. }]
        ));
    }

    // With the submission queue full and a kernel that takes nothing for now,
    // file operations stay queued, in order, for the next turn: no error, and
    // one try per call. Any other failure is an error.
    #[test]
    fn full_ring_leaves_file_operations_for_the_next_turn() {
        let f = TestFile::new(u64::from(MIB));
        let mut d = file_driver(f.open(), Idle, Vec::new());
        let nop = opcode::Nop::new().build();
        while !d.ring.submission().is_full() {
            // SAFETY: a no-op points to no memory of ours and names no fd.
            unsafe { d.push(&nop) }.expect("push");
        }
        d.actions = (0..3)
            .map(|i| read_of(i, 0, BLOCK))
            .chain([Action::Trim {
                offset: 0,
                len: u64::from(BLOCK),
            }])
            .collect();
        d.perform_actions(&mut None).expect("actions");
        let in_flight = d.in_flight;
        for errno in [libc::EBUSY, libc::EAGAIN, libc::EINTR] {
            d.submit_fault = Some((errno, 0));
            d.submit_files().expect("transient");
            assert_eq!(d.submit_fault, Some((errno, 1)), "tries");
            assert_eq!(d.files.waiting(), (3, 0, 1));
            assert_eq!((d.files.in_kernel(), d.in_flight), (0, in_flight));
        }
        d.submit_fault = Some((libc::EBADF, 0));
        let err = d.submit_files().expect_err("not transient");
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
        assert_eq!((d.files.in_kernel(), d.in_flight), (0, in_flight));
        assert!(d.ledger.borrow().files_pushed.is_empty());

        d.submit_fault = None;
        d.submit_files().expect("submit");
        use Kind::{Read, Trim};
        assert_eq!(kinds_pushed(&d), [Trim, Read, Read, Read]);
        // Counted too when only the second push found room: `Drop` relies on it.
        assert_eq!(d.in_flight, in_flight + 4);
        turn_until_events(&mut d, 3);
    }

    // Once the machine has stopped, a completion makes no event, and neither
    // queued Trims nor those with the kernel are waited for.
    #[test]
    fn after_stopped_no_event_and_no_wait_for_trims() {
        let f = TestFile::new(u64::from(MIB));
        let trim = Action::Trim {
            offset: 0,
            len: (TRIM_OPS_MAX as u64 + 3) * TRIM_CHUNK,
        };
        let sync = Action::Sync { io: IoId(1) };
        let mut d = file_driver(f.open(), Idle, vec![trim, sync, Action::Stopped]);
        assert!(d.stopped);
        assert_eq!(d.files.in_kernel(), TRIM_OPS_MAX + 1);
        d.finish_sends().expect("finish");
        assert_eq!(d.files.in_kernel(), TRIM_OPS_MAX + 1, "waited");
        assert_eq!(d.files.waiting(), (0, 0, 3));
        let deadline = Instant::now() + SCENARIO_TIMEOUT;
        while d.files.in_kernel() > 0 {
            assert!(Instant::now() < deadline, "operations never completed");
            turn(&mut d);
            assert!(d.events.is_empty());
        }
    }

    /// `Fatal` at the first tick.
    struct FatalOnTick;
    impl Machine for FatalOnTick {
        fn handle(&mut self, _: Time, _: Event, _: &mut Vec<Action>) {}
        fn tick(&mut self, _: Time, out: &mut Vec<Action>) {
            out.push(Action::Fatal {
                reason: "INV-1: test".to_string(),
            });
        }
        fn check_invariants(&self, _: &dyn emberkv_core::api::DiskView) -> Result<(), String> {
            Ok(())
        }
        fn phase(&self) -> emberkv_core::api::Phase {
            emberkv_core::api::Phase::Ready
        }
    }

    const BIG_OPS: usize = 64;

    /// 64 operations of 1 MiB: a read, a write of an owned buffer, a read, a
    /// write of `shared`, and so on.
    fn big_ops(shared: &Rc<AlignedBuf>) -> Vec<Action> {
        (0..BIG_OPS as u64)
            .map(|i| {
                let offset = i * u64::from(MIB);
                match i % 4 {
                    0 | 2 => read_of(i, offset, MIB),
                    1 => write_of(i, offset, MIB, 5),
                    _ => Action::Write {
                        io: IoId(i),
                        offset,
                        buf: IoBuf::Shared {
                            buf: shared.clone(),
                            start: 0,
                            len: MIB,
                        },
                    },
                }
            })
            .collect()
    }

    /// Drops `d` and checks that no buffer went before its operation was over.
    /// Returns how many file operations were with the kernel at the start.
    fn drop_and_check<M: Machine>(d: Driver<M>, shared: &Rc<AlignedBuf>) -> usize {
        let (record, ledger) = (d.drop_record.clone(), d.ledger.clone());
        drop(d);
        let record = record.get().expect("record");
        let ledger = ledger.borrow();
        assert_eq!(ledger.files_freed_too_early, Vec::<u64>::new());
        assert_eq!(record.leaked, record.in_flight_at_release > 0);
        if record.leaked {
            eprintln!("note: the disk was too slow, buffers were leaked: {record:?}");
        } else {
            assert_eq!(ledger.files_freed.len(), ledger.files_pushed.len());
            assert!(ledger.files_with_kernel.is_empty());
            assert_eq!(Rc::strong_count(shared), 1);
        }
        record.files_at_start
    }

    /// Criterion 8, `rounds` times: the driver is dropped, or `run` fails and
    /// then the driver is dropped, with reads and writes of 1 MiB in flight.
    fn end_with_big_operations_in_flight(rounds: u32) {
        let f = TestFile::new(BIG_OPS as u64 * u64::from(MIB));
        let shared = Rc::new(AlignedBuf::zeroed(MIB as usize).expect("buffer"));
        let mut left_by_fatal = 0;
        for round in 0..rounds {
            let d = file_driver(f.open(), Idle, big_ops(&shared));
            if round % 2 == 0 {
                // With the kernel, not just in the submission queue.
                d.ring.submit().expect("submit");
            }
            assert_eq!(drop_and_check(d, &shared), BIG_OPS);

            let mut d = file_driver(f.open(), FatalOnTick, big_ops(&shared));
            let err = d.run(&AtomicBool::new(false)).expect_err("fatal");
            assert!(err.to_string().contains("INV-1: test"), "{err}");
            left_by_fatal += drop_and_check(d, &shared);
        }
        println!("c8: {rounds} rounds, {left_by_fatal} operations in flight after Fatal");
        assert!(left_by_fatal > 0, "Fatal never came with one in flight");
    }

    #[test]
    fn c8_no_buffer_is_freed_before_its_operation_ends() {
        end_with_big_operations_in_flight(5);
    }

    #[test]
    #[ignore = "100 rounds; run with --release -- --ignored"]
    fn c8_no_buffer_is_freed_before_its_operation_ends_100_rounds() {
        end_with_big_operations_in_flight(100);
    }

    // Criterion 8, the last resort: if an operation does not end in time, the
    // buffers of file operations are leaked, not freed. Operations not
    // submitted are dropped: the kernel never saw them.
    #[test]
    fn c8_drop_leaks_file_buffers_when_an_operation_never_completes() {
        let f = TestFile::new(u64::from(MIB));
        let shared = Rc::new(AlignedBuf::zeroed(BLOCK as usize).expect("buffer"));
        let write = |io| Action::Write {
            io: IoId(io),
            offset: 0,
            buf: IoBuf::Shared {
                buf: shared.clone(),
                start: 0,
                len: BLOCK,
            },
        };
        let waiting = 10;
        let writes = (0..(FILE_OPS_MAX + waiting) as u64).map(write).collect();
        let mut d = file_driver(f.open(), Idle, writes);
        assert_eq!(Rc::strong_count(&shared), 1 + FILE_OPS_MAX + waiting);
        // One more than was pushed: it never completes.
        d.in_flight += 1;
        let (record, ledger) = (d.drop_record.clone(), d.ledger.clone());
        drop(d);
        let record = record.get().expect("record");
        assert_eq!((record.leaked, record.in_flight_at_release), (true, 1));
        assert_eq!(record.files_at_start, FILE_OPS_MAX);
        assert_eq!(ledger.borrow().files_freed, Vec::<u64>::new());
        assert_eq!(Rc::strong_count(&shared), 1 + FILE_OPS_MAX);
    }

    // The driver hands a failed or short operation to the machine and does not
    // try it again: a write or a sync because of D-15, a read because that is
    // up to the machine.
    #[test]
    fn failed_operation_is_reported_and_not_retried() {
        let os = |errno| Some(IoError::Os(errno));
        let mut cases = vec![
            (Kind::Write, BLOCK as i32, os(libc::EIO)),
            (Kind::Write, 0, os(libc::EIO)),
            (Kind::Read, BLOCK as i32, Some(IoError::ShortRead)),
            (Kind::Read, 0, Some(IoError::ShortRead)),
        ];
        for kind in [Kind::Read, Kind::Write, Kind::Sync] {
            for errno in [libc::EINTR, libc::EAGAIN, libc::ECANCELED, libc::EIO] {
                cases.push((kind, -errno, os(errno)));
            }
        }
        for (kind, res, want) in cases {
            let f = TestFile::new(u64::from(MIB));
            let mut d = file_driver(f.open(), Idle, Vec::new());
            d.actions.push(match kind {
                Kind::Read => read_of(4, 0, 2 * BLOCK),
                Kind::Write => write_of(4, 0, 2 * BLOCK, 1),
                _ => Action::Sync { io: IoId(4) },
            });
            d.perform_actions(&mut None).expect("actions");
            let (seq, _) = d.files.start_next().expect("operation");
            d.complete(pack(kind, seq), res).expect("complete");
            d.submit_files().expect("submit");
            let (got, io, err) = match &d.events[..] {
                [Event::ReadDone { io, result }] => (Kind::Read, io, result.as_ref().err()),
                [Event::WriteDone { io, result }] => (Kind::Write, io, result.as_ref().err()),
                [Event::SyncDone { io, result }] => (Kind::Sync, io, result.as_ref().err()),
                _ => panic!("{kind:?} {res}: {} events", d.events.len()),
            };
            assert_eq!((got, io.0, err), (kind, 4, want.as_ref()), "{res}");
            assert_eq!((d.files.in_kernel(), d.files.waiting()), (0, (0, 0, 0)));
            let pushed = kinds_pushed(&d);
            assert!(pushed.is_empty(), "{kind:?} {res}: retried");
        }
    }

    // `Action::Sync` is an fdatasync, not an fsync.
    #[test]
    fn sync_has_the_datasync_flag() {
        const IORING_OP_FSYNC: u8 = 3;
        const IORING_FSYNC_DATASYNC: u32 = 1;
        let (kind, entry) = file_entry(types::Fd(0), &mut FileOp::Sync { io: IoId(1) });
        assert_eq!(kind, Kind::Sync);
        assert_eq!(std::mem::size_of_val(&entry), 64);
        // SAFETY: an `Entry` is one 64-byte `struct io_uring_sqe` (checked
        // above), made of integers and built from zeroed memory.
        let sqe: [u8; 64] = unsafe { std::mem::transmute_copy(&entry) };
        // Kernel ABI: the opcode is byte 0, `fsync_flags` bytes 28 to 31.
        assert_eq!(sqe[0], IORING_OP_FSYNC);
        let flags = u32::from_ne_bytes([sqe[28], sqe[29], sqe[30], sqe[31]]);
        assert_eq!(flags, IORING_FSYNC_DATASYNC);
    }

    /// Answers every GET with its key and stops when asked to, or at a given
    /// tick. Counts its calls, and notes how many file operations had been
    /// pushed at the first `ReadDone`.
    #[derive(Default)]
    struct Echo {
        ledger: Rc<std::cell::RefCell<Ledger>>,
        events: u32,
        ticks: u32,
        stop_at_tick: Option<u32>,
        pushed_at_first_read: Option<usize>,
    }
    impl Machine for Echo {
        fn handle(&mut self, _: Time, ev: Event, out: &mut Vec<Action>) {
            self.events += 1;
            match ev {
                Event::Request {
                    conn,
                    req_id,
                    op: Op::Get { key, .. },
                } => out.push(Action::Reply {
                    conn,
                    req_id,
                    resp: Response::Value(key),
                }),
                Event::ReadDone { .. } => {
                    let pushed = self.ledger.borrow().files_pushed.len();
                    self.pushed_at_first_read.get_or_insert(pushed);
                }
                Event::Shutdown => out.push(Action::Stopped),
                _ => {}
            }
        }
        fn tick(&mut self, _: Time, out: &mut Vec<Action>) {
            self.ticks += 1;
            if self.stop_at_tick == Some(self.ticks) {
                out.push(Action::Stopped);
            }
        }
        fn check_invariants(&self, _: &dyn emberkv_core::api::DiskView) -> Result<(), String> {
            Ok(())
        }
        fn phase(&self) -> emberkv_core::api::Phase {
            emberkv_core::api::Phase::Ready
        }
    }

    // A finished file operation makes room for a waiting one at once, before
    // the machine is called.
    #[test]
    fn waiting_files_are_submitted_right_after_the_reap() {
        let f = TestFile::new(u64::from(MIB));
        let reads = (0..FILE_OPS_MAX as u64 + 1).map(|i| read_of(i, 0, BLOCK));
        let mut d = file_driver(f.open(), Echo::default(), reads.collect());
        d.machine.ledger = d.ledger.clone();
        assert_eq!(kinds_pushed(&d).len(), FILE_OPS_MAX);
        let deadline = Instant::now() + SCENARIO_TIMEOUT;
        while d.machine.pushed_at_first_read.is_none() {
            assert!(Instant::now() < deadline, "no read completed");
            d.stopped = false;
            d.machine.stop_at_tick = Some(d.machine.ticks + 1);
            d.run(&AtomicBool::new(false)).expect("run");
        }
        assert_eq!(d.machine.pushed_at_first_read, Some(FILE_OPS_MAX + 1));
    }

    // `Stopped` out of `open`: `run` returns without calling the machine, even
    // with the stop flag set.
    #[test]
    fn machine_that_stopped_while_opening_is_not_called() {
        let f = TestFile::new(0);
        let mut d = file_driver(f.open(), Echo::default(), vec![Action::Stopped]);
        for _ in 0..2 {
            d.run(&AtomicBool::new(true)).expect("run");
            assert_eq!((d.machine.events, d.machine.ticks), (0, 0));
        }
    }

    // While the last responses are written out after `Stopped`, `Trim` chunks
    // that end make no room for waiting ones.
    #[test]
    fn no_trim_is_submitted_while_the_last_sends_finish() {
        let f = TestFile::new(u64::from(MIB));
        let (mut d, peer, _id) = driver_with_blocked_send();
        d.file = Some(f.open());
        for _ in 0..TRIM_OPS_MAX + 3 {
            d.files.trim(0, u64::from(BLOCK)).expect("trim");
        }
        d.submit_files().expect("submit");
        d.stopped = true;
        d.finish_sends().expect("finish");
        assert!(d.files.in_kernel() < TRIM_OPS_MAX, "no chunk ended");
        assert_eq!(d.files.waiting(), (0, 0, 3));
        drop(peer);
    }

    // -----------------------------------------------------------------------
    // Socket operations while the kernel takes nothing for now
    // -----------------------------------------------------------------------

    const TRANSIENT: [i32; 3] = [libc::EBUSY, libc::EAGAIN, libc::EINTR];

    /// A driver on a ring of 4 entries, so that the queue is often full.
    fn small_driver<M: Machine>(machine: M) -> Driver<M> {
        let ring = IoUring::builder()
            .setup_single_issuer()
            .setup_defer_taskrun()
            .build(4)
            .expect("ring");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        Driver::assemble(ring, Some(listener), hello(), None, machine, Vec::new()).expect("driver")
    }

    /// Fills the submission queue with no-ops.
    fn fill_queue<M: Machine>(d: &mut Driver<M>) {
        let nop = opcode::Nop::new().build();
        while !d.ring.submission().is_full() {
            // SAFETY: a no-op points to no memory of ours and names no fd.
            unsafe { d.push(&nop) }.expect("push");
        }
    }

    /// A driver with one connection, whose receive is in flight.
    fn driver_with_connection() -> (Driver<Idle>, TcpStream, u64) {
        let addr = "127.0.0.1:0".parse().expect("addr");
        let mut d = Driver::new(Idle, addr, hello()).expect("driver");
        let peer = TcpStream::connect(d.local_addr()).expect("connect");
        peer.set_read_timeout(Some(SCENARIO_TIMEOUT))
            .expect("timeout");
        let deadline = Instant::now() + SCENARIO_TIMEOUT;
        while d.conns.is_empty() {
            assert!(Instant::now() < deadline, "connection never accepted");
            turn(&mut d);
        }
        let id = *d.conns.keys().next().expect("conn");
        assert!(d.conns[&id].recv_in_flight);
        (d, peer, id)
    }

    /// Queues a response on connection `id` while the submission queue is full
    /// and the kernel refuses with `errno`: its send lands in the backlog.
    fn send_into_backlog(d: &mut Driver<Idle>, id: u64, errno: i32) {
        fill_queue(d);
        d.submit_fault = Some((errno, 0));
        let reply = ResponseFrame {
            status: Status::Ok,
            req_id: 1,
            payload: vec![7; 100],
        };
        d.queue(id, &reply, Answer::Driver);
        d.flush().expect("a transient error");
        assert_eq!(backlog_of(d), [(Kind::Send, id)]);
        assert!(d.conns[&id].send_in_flight);
    }

    /// Kinds and connection ids of the backlog, oldest first.
    fn backlog_of<M: Machine>(d: &Driver<M>) -> Vec<(Kind, u64)> {
        let user_data = d.backlog.iter().map(|e| e.get_user_data());
        user_data.map(|u| unpack(u).expect("kind")).collect()
    }

    /// One client of the test below: `ROUNDS` times, sends `PIPELINED` GETs and
    /// reads their replies, which must come in order.
    fn echo_client(addr: SocketAddr) {
        use std::io::{Read, Write};
        const ROUNDS: u32 = 30;
        const PIPELINED: u32 = 5;
        let get = |req_id: u32| RequestFrame {
            opcode: Opcode::Get,
            class: Class::Durable,
            req_id,
            ttl_s: 0,
            key: format!("key-{req_id}").into_bytes(),
            value: Vec::new(),
        };
        let mut s = TcpStream::connect(addr).expect("connect");
        s.set_read_timeout(Some(SCENARIO_TIMEOUT)).expect("timeout");
        let (mut got, mut next) = (Vec::new(), 0);
        for round in 1..=ROUNDS {
            let mut bytes = Vec::new();
            for req_id in next..round * PIPELINED {
                emberkv_proto::encode_request(&get(req_id), &mut bytes);
            }
            s.write_all(&bytes).expect("write");
            while next < round * PIPELINED {
                if let Parsed::Frame { frame, consumed } = emberkv_proto::parse_response(&got) {
                    assert_eq!((frame.req_id, frame.payload), (next, get(next).key));
                    got.drain(..consumed);
                    next += 1;
                    continue;
                }
                let mut buf = [0; 4096];
                let n = s.read(&mut buf).expect("read");
                assert!(n > 0, "closed after {next} replies");
                got.extend_from_slice(&buf[..n]);
            }
        }
    }

    // `run` survives a kernel that refuses every hand-over of a full queue:
    // each of 20 connections on a ring of 4 gets every reply, in order.
    #[test]
    fn refused_submits_neither_end_run_nor_reorder_a_connection() {
        for errno in TRANSIENT {
            let mut d = small_driver(Echo::default());
            d.submit_fault = Some((errno, 0));
            let addr = d.local_addr();
            let stop = AtomicBool::new(false);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let clients: Vec<_> = (0..20)
                        .map(|_| std::thread::spawn(move || echo_client(addr)))
                        .collect();
                    let results: Vec<_> = clients.into_iter().map(|c| c.join()).collect();
                    stop.store(true, Ordering::Release);
                    assert!(results.iter().all(|r| r.is_ok()), "a client failed");
                });
                let result = d.run(&stop);
                let tries = d.submit_fault.map_or(0, |(_, tries)| tries);
                let too_early = d.ledger.borrow().freed_too_early.clone();
                // Closes the connections, so no client waits after an error.
                drop(d);
                result.expect("run");
                assert!(tries > 0, "errno {errno}: the queue was never full");
                assert_eq!(too_early, Vec::<u64>::new());
            });
        }
    }

    // What waits in the backlog goes to the ring in order, a cancel after what
    // it cancels. Until then its connection lives as if it were submitted, but
    // it does not count as with the kernel. One try per turn; files wait
    // behind it.
    #[test]
    fn backlog_keeps_the_order_and_the_connection() {
        let f = TestFile::new(u64::from(MIB));
        for errno in TRANSIENT {
            let (mut d, peer, id) = driver_with_connection();
            d.file = Some(f.open());
            send_into_backlog(&mut d, id, errno);
            let in_flight = d.in_flight;
            d.close_conn(id).expect("close");
            let want = [(Kind::Send, id), (Kind::Cancel, id), (Kind::Cancel, id)];
            assert_eq!(backlog_of(&d), want);
            assert_eq!(d.submit_fault, Some((errno, 1)), "tries");
            d.push_backlog().expect("a transient error");
            assert_eq!(backlog_of(&d), want);
            d.files.read(IoId(1), 0, BLOCK).expect("read");
            d.submit_files().expect("submit");
            assert_eq!(d.files.waiting(), (1, 0, 0));
            assert_eq!(d.submit_fault, Some((errno, 2)), "tries");
            assert_eq!(d.in_flight, in_flight);
            assert!(d.conns.contains_key(&id), "freed with its send waiting");

            // The wait hands over the queue, so there is room again.
            let deadline = Instant::now() + SCENARIO_TIMEOUT;
            while d.conns.contains_key(&id) {
                assert!(Instant::now() < deadline, "connection never dropped");
                turn(&mut d);
                d.push_backlog().expect("push");
            }
            assert!(d.backlog.is_empty());
            assert_eq!(freed(&d.ledger), (vec![id], vec![]));
            d.submit_files().expect("submit");
            // `ConnClosed` and `ReadDone`.
            turn_until_events(&mut d, 2);
            drop(peer);
        }
    }

    // An error that is not transient is still one, and a refused entry of the
    // backlog keeps its place.
    #[test]
    fn other_submit_errors_are_errors() {
        let (mut d, _peer, id) = driver_with_connection();
        fill_queue(&mut d);
        d.submit_fault = Some((libc::EBADF, 0));
        let err = d.arm_accept().expect_err("not transient");
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
        assert!(d.backlog.is_empty());
        send_into_backlog(&mut d, id, libc::EAGAIN);
        d.submit_fault = Some((libc::EBADF, 0));
        let err = d.push_backlog().expect_err("not transient");
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
        assert_eq!(backlog_of(&d), [(Kind::Send, id)]);
        d.submit_fault = None;
    }

    // With a backlog the loop does not sit out a wait first.
    #[test]
    fn wait_only_submits_with_a_backlog() {
        let mut d = small_driver(Idle);
        d.backlog.push_back(opcode::Nop::new().build());
        let started = Instant::now();
        d.wait(SCENARIO_TIMEOUT).expect("wait");
        assert!(started.elapsed() < SCENARIO_TIMEOUT / 2, "waited");
        d.push_backlog().expect("push");
        assert_eq!((d.backlog.len(), d.in_flight), (0, 2));
    }

    // Drop with a backlog waits only for what is in the ring. Its own cancel
    // gets there although the queue is full at first: without it the accept
    // would never end, and the buffers would leak.
    #[test]
    fn drop_with_a_backlog_waits_only_for_the_ring() {
        for errno in TRANSIENT {
            let (mut d, peer, id) = driver_with_connection();
            send_into_backlog(&mut d, id, errno);
            let in_flight = d.in_flight;
            let (record, ledger) = (d.drop_record.clone(), d.ledger.clone());
            let pushed = ledger.borrow().pushed;
            let started = Instant::now();
            drop(d);
            assert!(started.elapsed() < DROP_DRAIN_WAIT, "drop gave up waiting");
            assert_eq!(
                record.get(),
                Some(DropRecord {
                    in_flight_at_start: in_flight,
                    files_at_start: 0,
                    in_flight_at_release: 0,
                    leaked: false,
                })
            );
            assert_eq!(freed(&ledger), (vec![id], vec![]));
            // Only the cancel was pushed; the send was forgotten.
            assert_eq!(ledger.borrow().pushed, pushed + 1);
            drop(peer);
        }
    }

    // After `Stopped`, a response that waits in the backlog is still written.
    #[test]
    fn stop_writes_out_a_response_from_the_backlog() {
        use std::io::Read;
        for errno in TRANSIENT {
            let (mut d, mut peer, id) = driver_with_connection();
            send_into_backlog(&mut d, id, errno);
            d.stopped = true;
            let started = Instant::now();
            d.finish_sends().expect("finish");
            assert!(started.elapsed() < STOP_FLUSH_WAIT, "gave up");
            assert!(!d.conns[&id].has_unsent());
            peer.read_exact(&mut [0; 100]).expect("response");
        }
    }

    // After `Stopped`, a send the kernel never takes holds `run` up no longer
    // than one whose client does not read.
    #[test]
    fn stop_gives_up_on_a_send_the_kernel_never_takes() {
        let (mut d, _peer, id) = driver_with_connection();
        send_into_backlog(&mut d, id, libc::EAGAIN);
        d.wait_fault = Some((libc::EAGAIN, 0));
        d.stopped = true;
        let started = Instant::now();
        d.finish_sends().expect("finish");
        assert!(started.elapsed() < 2 * STOP_FLUSH_WAIT);
        assert_eq!(backlog_of(&d), [(Kind::Send, id)]);
        (d.submit_fault, d.wait_fault) = (None, None);
    }

    // A kernel that refuses everything for a while does not make the loop spin.
    #[test]
    fn loop_does_not_spin_while_the_kernel_refuses() {
        const TURNS: u32 = 50;
        for errno in [libc::EBUSY, libc::EAGAIN] {
            let mut d = small_driver(Echo::default());
            fill_queue(&mut d);
            d.submit_fault = Some((errno, 0));
            d.wait_fault = Some((errno, 0));
            d.arm_accept().expect("a transient error");
            d.machine.stop_at_tick = Some(TURNS);
            let started = Instant::now();
            d.run(&AtomicBool::new(false)).expect("run");
            assert!(started.elapsed() >= TURNS * REFUSED_PAUSE, "spinning");
            // One push of the backlog and one wait per turn.
            assert_eq!(d.submit_fault, Some((errno, 1 + TURNS)));
            assert_eq!(d.wait_fault, Some((errno, TURNS)));
            assert_eq!(backlog_of(&d), [(Kind::Accept, NO_CONN)]);
            (d.submit_fault, d.wait_fault) = (None, None);
        }
    }

    // Minimal machine for testing `run_embedded`, wakeups, queued events, and
    // delayed shutdown (`docs/stages/stage-9.md` T-9.1, Findings 3 & 9, P2/P3/P4/P9).
    #[derive(Default)]
    struct EmbeddedTestMachine {
        stop_delay_ticks: u32,
        shutting_down: bool,
        stopped: std::sync::Arc<AtomicBool>,
    }

    impl Machine for EmbeddedTestMachine {
        fn handle(&mut self, _now: Time, ev: Event, out: &mut Vec<Action>) {
            match ev {
                Event::Request { conn, req_id, .. } => {
                    out.push(Action::Reply {
                        conn,
                        req_id,
                        resp: Response::Ok,
                    });
                }
                Event::Shutdown => {
                    self.shutting_down = true;
                    if self.stop_delay_ticks == 0 {
                        self.stopped.store(true, Ordering::SeqCst);
                        out.push(Action::Reply {
                            conn: 0,
                            req_id: 999,
                            resp: Response::Ok,
                        });
                        out.push(Action::Stopped);
                    }
                }
                _ => {}
            }
        }

        fn tick(&mut self, now: Time, out: &mut Vec<Action>) {
            if self.shutting_down && !self.stopped.load(Ordering::SeqCst) {
                if self.stop_delay_ticks > 0 {
                    self.stop_delay_ticks -= 1;
                    out.push(Action::WakeAt {
                        mono_ns: now.mono_ns.saturating_add(5_000_000),
                    });
                } else {
                    self.stopped.store(true, Ordering::SeqCst);
                    out.push(Action::Reply {
                        conn: 0,
                        req_id: 999,
                        resp: Response::Ok,
                    });
                    out.push(Action::Stopped);
                }
            }
        }

        fn check_invariants(&self, _: &dyn emberkv_core::api::DiskView) -> Result<(), String> {
            Ok(())
        }

        fn phase(&self) -> emberkv_core::api::Phase {
            if self.stopped.load(Ordering::SeqCst) {
                emberkv_core::api::Phase::Stopped
            } else {
                emberkv_core::api::Phase::Ready
            }
        }
    }

    #[test]
    fn full_wake_socket_keeps_the_flag_until_the_driver_drains_it() {
        let (waker, receiver) = wake_pair().unwrap();
        let mut tx = &*waker.tx;
        loop {
            match tx.write(&[0]) {
                Ok(1) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                other => panic!("unexpected write result: {other:?}"),
            }
        }
        waker.wake(); // The socket cannot accept even one byte.
        assert!(receiver.signaled.load(Ordering::SeqCst));
    }

    #[test]
    fn failed_wake_write_allows_later_notification() {
        let (waker, receiver) = wake_pair().unwrap();
        waker.tx.shutdown(std::net::Shutdown::Write).unwrap();
        waker.wake();
        assert!(!receiver.signaled.load(Ordering::SeqCst));
    }

    // Kills P2 (`drain_wake` never clears flag) and P3 (wake poll never re-armed).
    #[test]
    fn run_embedded_wakes_promptly_and_clears_signaled_flag() {
        use std::sync::mpsc;

        let tf = TestFile::new(0);
        let (waker, wake_rx) = wake_pair().expect("wake_pair");
        let signaled = wake_rx.signaled.clone();
        let (req_tx, req_rx) = mpsc::channel::<Option<u32>>();
        let (rep_tx, rep_rx) = mpsc::channel::<u32>();
        // The driver may take a request on a turn of its own before `wake` sets the
        // flag, so the flag may be set while a request is handled; it must not stay set.
        let assert_flag_clears = || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while signaled.load(Ordering::SeqCst) {
                assert!(Instant::now() < deadline, "wake.signaled stays true (P2)");
                std::thread::sleep(Duration::from_micros(200));
            }
        };

        let driver_thread = std::thread::spawn(move || {
            let mut d =
                Driver::with_file_embedded(tf.open(), |_, _| EmbeddedTestMachine::default())
                    .expect("with_file_embedded");
            d.run_embedded(
                wake_rx,
                |_m, events| {
                    while let Ok(item) = req_rx.try_recv() {
                        match item {
                            Some(id) => {
                                events.push(Event::Request {
                                    conn: 1,
                                    req_id: id,
                                    op: Op::Stats,
                                });
                            }
                            None => events.push(Event::Shutdown),
                        }
                    }
                },
                |_conn, req_id, _resp| {
                    let _ = rep_tx.send(req_id);
                },
            )
            .expect("run_embedded");
        });

        // Request 1 primes the loop so subsequent wakeups must arm and re-arm PollAdd.
        req_tx.send(Some(1)).expect("send 1");
        waker.wake();
        assert_eq!(
            rep_rx.recv_timeout(Duration::from_secs(2)).expect("rep 1"),
            1
        );
        assert_flag_clears();

        let mut wait_total = Duration::ZERO;
        for id in 2..=5u32 {
            // Let the driver thread park in io_uring_enter before signaling.
            std::thread::sleep(Duration::from_millis(2));
            let t0 = Instant::now();
            req_tx.send(Some(id)).expect("send");
            waker.wake();
            assert_eq!(
                rep_rx.recv_timeout(Duration::from_secs(2)).expect("reply"),
                id
            );
            wait_total += t0.elapsed();
            assert_flag_clears();
        }
        req_tx.send(None).expect("shutdown");
        waker.wake();
        driver_thread.join().expect("join driver");

        // Each missed wakeup sleeps IDLE_WAIT (100 ms), so 4 missed wakeups take ~400 ms.
        assert!(
            wait_total < Duration::from_millis(200),
            "4 embedded wakeups took {wait_total:?}, expected well below 4 * IDLE_WAIT (P2/P3)"
        );
    }

    // Kills P4: the loop must not sleep for IDLE_WAIT when events are already queued.
    #[test]
    fn run_embedded_does_not_sleep_when_events_are_queued() {
        let tf = TestFile::new(0);
        let (_waker, wake_rx) = wake_pair().expect("wake_pair");
        let mut d = Driver::with_file_embedded(tf.open(), |_, _| EmbeddedTestMachine::default())
            .expect("with_file_embedded");
        let mut sent = 0u32;
        let mut replied = 0u32;
        let started = Instant::now();
        d.run_embedded(
            wake_rx,
            |_m, events| {
                if sent < 5 {
                    sent += 1;
                    events.push(Event::Request {
                        conn: 1,
                        req_id: sent,
                        op: Op::Stats,
                    });
                } else {
                    events.push(Event::Shutdown);
                }
            },
            |_conn, _req_id, _resp| {
                replied += 1;
            },
        )
        .expect("run_embedded");
        let took = started.elapsed();
        assert_eq!(replied, 6); // 5 requests + shutdown reply
                                // With P4 each queued event sleeps IDLE_WAIT (100 ms) -> ~500 ms.
        assert!(
            took < Duration::from_millis(200),
            "5 queued events took {took:?}, expected no IDLE_WAIT sleep (P4)"
        );
    }

    // Kills P9: `run_embedded` must keep running until `Action::Stopped`, not
    // return as soon as `Event::Shutdown` is queued.
    #[test]
    fn run_embedded_waits_for_stopped_after_shutdown() {
        let tf = TestFile::new(0);
        let (_waker, wake_rx) = wake_pair().expect("wake_pair");
        let stopped = std::sync::Arc::new(AtomicBool::new(false));
        let stopped_check = stopped.clone();
        let mut d = Driver::with_file_embedded(tf.open(), |_, _| EmbeddedTestMachine {
            stop_delay_ticks: 3,
            shutting_down: false,
            stopped,
        })
        .expect("with_file_embedded");
        let mut shutdown_queued = false;
        let mut got_shutdown_reply = false;
        d.run_embedded(
            wake_rx,
            |_m, events| {
                if !shutdown_queued {
                    shutdown_queued = true;
                    events.push(Event::Shutdown);
                }
            },
            |conn, req_id, _resp| {
                if conn == 0 && req_id == 999 {
                    got_shutdown_reply = true;
                }
            },
        )
        .expect("run_embedded");
        assert!(
            stopped_check.load(Ordering::SeqCst),
            "run_embedded returned before Action::Stopped (P9)"
        );
        assert!(
            got_shutdown_reply,
            "run_embedded returned before final shutdown reply (P9)"
        );
    }

    // Finding 9: a second `run_embedded` call on the same Driver must fail
    // instead of replacing `wake_rx` while a prior poll could still be in the ring.
    #[test]
    fn run_embedded_refuses_second_call() {
        let tf = TestFile::new(0);
        let (_w1, rx1) = wake_pair().expect("wake_pair 1");
        let mut d = Driver::with_file_embedded(tf.open(), |_, _| EmbeddedTestMachine::default())
            .expect("with_file_embedded");
        d.run_embedded(rx1, |_m, events| events.push(Event::Shutdown), |_, _, _| {})
            .expect("first run_embedded");
        let (_w2, rx2) = wake_pair().expect("wake_pair 2");
        let err = d
            .run_embedded(rx2, |_m, _events| {}, |_, _, _| {})
            .expect_err("second run_embedded must fail");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    }
}
