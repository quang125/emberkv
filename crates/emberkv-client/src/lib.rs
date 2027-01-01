//! Synchronous client library with shard routing (`docs/architecture.md`
//! section 17, `docs/protocol.md`).
//!
//! `Client::connect` asks the base port for `nshards` and `hash_seed` with
//! `HELLO`, then keeps one connection per shard (shard `i` listens on
//! `port_base + i`). Every command hashes its key and goes to the shard the
//! hash names. A [`Pipeline`] starts sending to the participating shards in
//! each round before it reads their answers, so the shards work concurrently.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::thread;

use emberkv_hash::{key_hash, KeyHash, KEY_MAX, VAL_MAX};
use emberkv_proto::{
    parse_response, Hello, Opcode, Parsed, ResponseFrame, FRAME_REQ_MAX, FRAME_REQ_MIN,
    FRAME_RESP_MIN, PROTO_VER,
};

pub use emberkv_hash::Class;
pub use emberkv_proto::Status;

/// Fixed read buffer size per connection (matches `emberkv-bench` RESP).
const READ_BUF_SIZE: usize = 64 * 1024;

/// Largest valid wire response frame: 4-byte length prefix + `FRAME_RESP_MIN`
/// (8) + 65 536-byte max response payload (`docs/protocol.md` section 1).
const RESP_FRAME_WIRE_MAX: usize = 4 + FRAME_RESP_MIN as usize + 65_536;

/// Maximum bytes to try in a nonblocking write on the calling thread before
/// handing the rest to a scoped writer. Sized at 2 MiB (same in `emberkv-bench`
/// RESP) so pipelined batches up to depth 1024 with values up to 1 KiB
/// (~1.35 MiB worst-case with 255-byte keys and RESP `PX` TTL) stay on the
/// same single nonblocking write path in both protocols, falling back to the
/// scoped writer only if the kernel socket buffer fills or the batch exceeds
/// this bound.
const DIRECT_WRITE_MAX: usize = 2 * 1024 * 1024;

/// CONN_PENDING_MAX in docs/formats.md section 1.
const PIPELINE_BATCH_MAX: usize = 1024;

/// Most request IDs skipped after one exchange.
const ID_SKIP_MAX: u32 = 16;

/// One answer of a [`Pipeline`]: the status and the payload of the response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub status: Status,
    pub payload: Vec<u8>,
}

fn invalid_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn invalid_input(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

/// Encodes a request frame directly from slices into `out` without allocating
/// an owned `RequestFrame` or copying `key` and `value` beforehand.
fn encode_request_parts(
    opcode: Opcode,
    class: Class,
    req_id: u32,
    ttl_s: u32,
    key: &[u8],
    value: &[u8],
    out: &mut Vec<u8>,
) {
    let body_len = (FRAME_REQ_MIN as usize)
        .saturating_add(key.len())
        .saturating_add(value.len());
    let frame_len = u32::try_from(body_len).unwrap_or(u32::MAX);
    let key_len = u16::try_from(key.len()).unwrap_or(u16::MAX);
    let wire_class = match opcode {
        Opcode::Hello | Opcode::Stats => Class::Cache.code(),
        Opcode::Get | Opcode::Put | Opcode::Delete => class.code(),
    };
    out.reserve(4usize.saturating_add(body_len));
    out.extend_from_slice(&frame_len.to_le_bytes());
    out.push(opcode as u8);
    out.push(wire_class);
    out.extend_from_slice(&key_len.to_le_bytes());
    out.extend_from_slice(&req_id.to_le_bytes());
    out.extend_from_slice(&ttl_s.to_le_bytes());
    out.extend_from_slice(key);
    out.extend_from_slice(value);
}

/// Metadata for one queued request in a [`Pipeline`], stored in a reused
/// per-connection vector so pipelining does no per-request heap allocation.
struct PipeItem {
    pos: usize,
    frame_start: usize,
    received: bool,
}

/// Socket, read buffer, and protocol state of one shard connection, kept
/// separate from the write and pipeline scratch buffers so pipeline rounds
/// can borrow them disjointly.
struct ConnIo {
    stream: TcpStream,
    /// Fixed-length read buffer (initialized once to `READ_BUF_SIZE` on first
    /// read); unread bytes occupy `rbuf[rpos..rlen]`.
    rbuf: Vec<u8>,
    rpos: usize,
    rlen: usize,
    /// The next unused ID, or zero once this connection's ID space is exhausted.
    next_req_id: u32,
    /// True after at least one request/batch has completed on this connection,
    /// enabling the idle-socket unsolicited-bytes check before the next send.
    idle_after_request: bool,
    broken: bool,
}

/// One connection to one shard. After an I/O or framing error the byte
/// stream can no longer be trusted (a request may be half sent, an answer
/// half read), so the connection refuses every later use.
struct Conn {
    io: ConnIo,
    /// Reused wire write buffer for both single requests and pipelined batches.
    wbuf: Vec<u8>,
    /// Reused per-batch item metadata for pipelined rounds on this shard.
    pipe_items: Vec<PipeItem>,
    /// First `req_id` assigned to the active pipeline round on this shard.
    round_base_id: u32,
}

type WriterSpawner =
    for<'scope, 'env> fn(
        &'scope thread::Scope<'scope, 'env>,
        TcpStream,
        &'env [u8],
    ) -> io::Result<thread::ScopedJoinHandle<'scope, io::Result<()>>>;

fn spawn_pipeline_writer<'scope, 'env>(
    scope: &'scope thread::Scope<'scope, 'env>,
    mut writer_stream: TcpStream,
    out: &'env [u8],
) -> io::Result<thread::ScopedJoinHandle<'scope, io::Result<()>>> {
    thread::Builder::new().spawn_scoped(scope, move || {
        let res = writer_stream.write_all(out);
        if res.is_err() {
            let _ = writer_stream.shutdown(Shutdown::Both);
        }
        res
    })
}

impl ConnIo {
    fn new(stream: TcpStream) -> io::Result<ConnIo> {
        stream.set_nodelay(true)?;
        Ok(ConnIo {
            stream,
            rbuf: Vec::new(),
            rpos: 0,
            rlen: 0,
            next_req_id: 1,
            idle_after_request: false,
            broken: false,
        })
    }

    #[cfg(test)]
    fn buffered_len(&self) -> usize {
        self.rlen - self.rpos
    }

    /// Whether the ID space still holds `count` requests sent in groups,
    /// including the skip between two groups.
    fn has_ids_for(&self, count: usize) -> bool {
        let skips = count.saturating_sub(1) / PIPELINE_BATCH_MAX;
        let needed = count as u64 + skips as u64 * u64::from(ID_SKIP_MAX);
        let left = match self.next_req_id {
            0 => 0,
            id => u64::from(u32::MAX - id) + 1,
        };
        needed <= left
    }

    fn take_req_id(&mut self) -> io::Result<u32> {
        let id = self.next_req_id;
        if id == 0 {
            return Err(request_ids_exhausted());
        }
        self.next_req_id = id.checked_add(1).unwrap_or(0);
        Ok(id)
    }

    /// Rejects any unsolicited bytes already buffered in `rbuf` or waiting in
    /// the socket receive buffer before a new request is sent (INV-22).
    fn ensure_idle(&mut self) -> io::Result<()> {
        if self.rpos < self.rlen {
            return Err(invalid_data(
                "unsolicited bytes buffered on idle connection",
            ));
        }
        if !self.idle_after_request {
            return Ok(());
        }
        self.stream.set_nonblocking(true)?;
        let mut byte = [0u8; 1];
        let peek = loop {
            match self.stream.peek(&mut byte) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => break other,
            }
        };
        let restore = self.stream.set_nonblocking(false);
        match peek {
            Ok(0) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "server closed the connection",
            )),
            Ok(_) => Err(invalid_data(
                "unsolicited bytes received while connection was idle",
            )),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => restore,
            Err(e) => Err(e),
        }
    }

    /// Validates that no leftover bytes remain when a request or batch ends,
    /// enables idle peeking, and skips IDs so a frame guessing the next
    /// sequential ID cannot race the idle peek and match a later exchange.
    fn finish_exchange(&mut self) -> io::Result<()> {
        if self.rpos < self.rlen {
            return Err(invalid_data(
                "unsolicited trailing bytes left after response",
            ));
        }
        self.idle_after_request = true;
        if self.next_req_id != 0 {
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_u32(self.next_req_id);
            let skip = 1 + (hasher.finish() as u32 & (ID_SKIP_MAX - 1));
            self.next_req_id = self.next_req_id.checked_add(skip).unwrap_or(0);
        }
        Ok(())
    }

    fn break_connection(&mut self) {
        if !self.broken {
            self.broken = true;
            let _ = self.stream.shutdown(Shutdown::Both);
        }
    }

    /// Runs `f` on a usable connection. Any error shuts down the socket and
    /// makes the connection unusable.
    fn guarded<T>(&mut self, f: impl FnOnce(&mut ConnIo) -> io::Result<T>) -> io::Result<T> {
        if self.broken {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection failed earlier and must not be reused",
            ));
        }
        let out = f(self);
        if out.is_err() {
            self.break_connection();
        }
        out
    }

    /// Reads until one whole response is available and returns it.
    fn read_response(&mut self) -> io::Result<ResponseFrame> {
        loop {
            match parse_response(&self.rbuf[self.rpos..self.rlen]) {
                Parsed::Frame { frame, consumed } => {
                    self.rpos += consumed;
                    if self.rpos == self.rlen {
                        self.rpos = 0;
                        self.rlen = 0;
                    }
                    return Ok(frame);
                }
                Parsed::Fatal => return Err(invalid_data("malformed response frame")),
                Parsed::NeedMore => {}
            }
            if self.rbuf.is_empty() {
                self.rbuf.resize(READ_BUF_SIZE, 0);
            }
            if self.rpos > 0 {
                let unread = self.rlen - self.rpos;
                self.rbuf.copy_within(self.rpos..self.rlen, 0);
                self.rpos = 0;
                self.rlen = unread;
            }
            if self.rlen == self.rbuf.len() {
                if self.rbuf.len() >= RESP_FRAME_WIRE_MAX {
                    return Err(invalid_data("malformed response frame"));
                }
                self.rbuf.resize(RESP_FRAME_WIRE_MAX, 0);
            }
            let end = (self.rlen + READ_BUF_SIZE).min(self.rbuf.len());
            let n = loop {
                match self.stream.read(&mut self.rbuf[self.rlen..end]) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    other => break other,
                }
            }?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "server closed the connection",
                ));
            }
            self.rlen += n;
        }
    }

    /// Starts writing one group without waiting for space in the socket's
    /// send buffer. The writer can finish while the caller reads replies.
    fn start_group<'scope, 'env>(
        &mut self,
        scope: &'scope thread::Scope<'scope, 'env>,
        out: &'env [u8],
        spawn_writer: WriterSpawner,
    ) -> io::Result<Option<thread::ScopedJoinHandle<'scope, io::Result<()>>>> {
        self.guarded(|conn| {
            let prefix = &out[..out.len().min(DIRECT_WRITE_MAX)];
            conn.stream.set_nonblocking(true)?;
            let written = loop {
                match conn.stream.write(prefix) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break Ok(0),
                    result => break result,
                }
            };
            let restore = conn.stream.set_nonblocking(false);
            let remaining = &out[written?..];
            restore?;
            if remaining.is_empty() {
                Ok(None)
            } else {
                Ok(Some(spawn_writer(
                    scope,
                    conn.stream.try_clone()?,
                    remaining,
                )?))
            }
        })
    }

    /// Matches every reply to its batch position and reports it as it arrives.
    fn read_group(
        &mut self,
        base_id: u32,
        group: &mut [PipeItem],
        replies: &mut [Reply],
        on_reply: &mut impl FnMut(usize),
    ) -> io::Result<()> {
        let mut remaining = group.len();
        while remaining > 0 {
            let resp = self.read_response()?;
            let Some(offset) = resp
                .req_id
                .checked_sub(base_id)
                .and_then(|d| usize::try_from(d).ok())
                .filter(|&d| d < group.len())
            else {
                return Err(invalid_data(format!(
                    "unexpected response id {}",
                    resp.req_id
                )));
            };
            let item = &mut group[offset];
            if item.received {
                return Err(invalid_data(format!(
                    "unexpected response id {}",
                    resp.req_id
                )));
            }
            item.received = true;
            let pos = item.pos;
            replies[pos] = Reply {
                status: resp.status,
                payload: resp.payload,
            };
            remaining -= 1;
            on_reply(pos);
        }
        self.finish_exchange()
    }
}

impl Conn {
    fn new(stream: TcpStream) -> io::Result<Conn> {
        Ok(Conn {
            io: ConnIo::new(stream)?,
            wbuf: Vec::new(),
            pipe_items: Vec::new(),
            round_base_id: 0,
        })
    }

    /// Encodes one request directly into the reused write buffer, sends it,
    /// and waits for its answer.
    fn call_parts(
        &mut self,
        opcode: Opcode,
        class: Class,
        req_id: u32,
        ttl_s: u32,
        key: &[u8],
        value: &[u8],
    ) -> io::Result<Reply> {
        self.wbuf.clear();
        encode_request_parts(opcode, class, req_id, ttl_s, key, value, &mut self.wbuf);
        let out = &self.wbuf;
        let res = self.io.guarded(|io| {
            io.ensure_idle()?;
            io.stream.write_all(out)?;
            let resp = io.read_response()?;
            if resp.req_id != req_id {
                return Err(invalid_data(format!(
                    "response for request {} while waiting for {}",
                    resp.req_id, req_id
                )));
            }
            io.finish_exchange()?;
            Ok(Reply {
                status: resp.status,
                payload: resp.payload,
            })
        });
        self.wbuf.clear();
        res
    }

    #[cfg(test)]
    fn start_group<'scope, 'env>(
        &mut self,
        scope: &'scope thread::Scope<'scope, 'env>,
        out: &'env [u8],
        spawn_writer: WriterSpawner,
    ) -> io::Result<Option<thread::ScopedJoinHandle<'scope, io::Result<()>>>> {
        self.io.start_group(scope, out, spawn_writer)
    }
}

struct InFlightGroup<'a, 'scope> {
    io: &'a mut ConnIo,
    base_id: u32,
    group: &'a mut [PipeItem],
    writer: Option<thread::ScopedJoinHandle<'scope, io::Result<()>>>,
    complete: bool,
}

impl InFlightGroup<'_, '_> {
    fn drain(mut self, replies: &mut [Reply], on_reply: &mut impl FnMut(usize)) -> io::Result<()> {
        let base_id = self.base_id;
        let group = &mut *self.group;
        let read = self
            .io
            .guarded(|io| io.read_group(base_id, group, replies, on_reply));
        let write = match self.writer.take() {
            Some(writer) => writer
                .join()
                .map_err(|_| io::Error::other("pipeline writer thread panicked"))?,
            None => Ok(()),
        };
        read?;
        write?;
        self.complete = true;
        Ok(())
    }
}

impl Drop for InFlightGroup<'_, '_> {
    fn drop(&mut self) {
        // If a callback unwinds, close before the scope joins blocked writers.
        if !self.complete {
            self.io.break_connection();
        }
    }
}

fn request_ids_exhausted() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "connection ran out of request IDs; reconnect to continue",
    )
}

/// Sends `HELLO` on `conn` and validates status, payload shape, reserved
/// bytes, `PROTO_VER`, `KEY_MAX`, and `VAL_MAX`.
fn handshake(conn: &mut Conn) -> io::Result<Hello> {
    let id = conn.io.take_req_id()?;
    let reply = conn.call_parts(Opcode::Hello, Class::Cache, id, 0, &[], &[])?;
    if reply.status != Status::Ok {
        return Err(io::Error::other(format!(
            "HELLO answered {:?}",
            reply.status
        )));
    }
    let hello = Hello::decode(&reply.payload).ok_or_else(|| invalid_data("bad HELLO payload"))?;
    if hello.proto_ver != PROTO_VER {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "server speaks protocol {}, this client speaks {PROTO_VER}",
                hello.proto_ver
            ),
        ));
    }
    if usize::from(hello.key_max) != KEY_MAX {
        return Err(invalid_data(format!(
            "server reports key_max {}, this client requires {KEY_MAX}",
            hello.key_max
        )));
    }
    if usize::try_from(hello.val_max) != Ok(VAL_MAX) {
        return Err(invalid_data(format!(
            "server reports val_max {}, this client requires {VAL_MAX}",
            hello.val_max
        )));
    }
    Ok(hello)
}

/// True when a request with this key and value fits one frame.
fn fits_frame(key: &[u8], value: &[u8]) -> bool {
    let body = (FRAME_REQ_MIN as usize)
        .saturating_add(key.len())
        .saturating_add(value.len());
    body <= FRAME_REQ_MAX as usize
}

/// A synchronous connection set to a store.
pub struct Client {
    hash_seed: u64,
    nshards: u16,
    /// Shard handled by the most recent single keyed command (`get`, `put`, `delete`).
    last_shard: u16,
    /// One connection per shard, indexed by shard id.
    conns: Vec<Conn>,
}

impl Client {
    /// Connects to `host:port_base`, learns `nshards` and `hash_seed` with
    /// `HELLO`, and when `nshards > 1` opens a connection to every other shard
    /// and verifies its `HELLO` matches. A `proto_ver` other than `PROTO_VER`,
    /// a `key_max` or `val_max` mismatch, non-zero reserved bytes, a `HELLO`
    /// that is not `OK`, `nshards == 0`, a port above 65535, a `shard_id` that
    /// does not match its port, or shards that disagree on `nshards` or
    /// `hash_seed` is an error.
    pub fn connect(host: &str, port_base: u16) -> io::Result<Client> {
        let mut first = Conn::new(TcpStream::connect((host, port_base))?)?;
        let hello = handshake(&mut first)?;
        if hello.nshards == 0 {
            return Err(invalid_data("server reports zero shards"));
        }
        if hello.shard_id != 0 {
            return Err(invalid_data(format!(
                "the base port answered as shard {}, not shard 0",
                hello.shard_id
            )));
        }
        let mut conns = Vec::with_capacity(usize::from(hello.nshards));
        conns.push(first);
        if hello.nshards > 1 {
            let last_shard = hello.nshards - 1;
            port_base.checked_add(last_shard).ok_or_else(|| {
                invalid_data(format!("shard {last_shard} would need a port above 65535"))
            })?;
            for shard in 1..hello.nshards {
                let port = port_base + shard;
                let mut conn = Conn::new(TcpStream::connect((host, port))?)?;
                let shard_hello = handshake(&mut conn)?;
                if shard_hello.nshards != hello.nshards {
                    return Err(invalid_data(format!(
                        "shard {shard} reports {} shards, expected {}",
                        shard_hello.nshards, hello.nshards
                    )));
                }
                if shard_hello.hash_seed != hello.hash_seed {
                    return Err(invalid_data(format!(
                        "shard {shard} reports hash_seed {}, expected {}",
                        shard_hello.hash_seed, hello.hash_seed
                    )));
                }
                if shard_hello.shard_id != shard {
                    return Err(invalid_data(format!(
                        "shard {shard} answered as shard {}, expected {shard}",
                        shard_hello.shard_id
                    )));
                }
                conns.push(conn);
            }
        }
        Ok(Client {
            hash_seed: hello.hash_seed,
            nshards: hello.nshards,
            last_shard: 0,
            conns,
        })
    }

    /// Number of shards in the connected store.
    pub fn nshards(&self) -> u16 {
        self.nshards
    }

    /// The shard id (`0..nshards`) that owns `key` of `class`, computed with
    /// `KeyHash::shard` of `emberkv-hash`.
    pub fn shard_for(&self, class: Class, key: &[u8]) -> u16 {
        if self.nshards == 1 {
            return 0;
        }
        let h = KeyHash(key_hash(self.hash_seed, class.code(), key));
        h.shard(self.nshards)
    }

    /// The shard that handled the most recent single keyed command (`get`,
    /// `put`, `delete`), allowing callers to account per-shard stats without
    /// hashing the key a second time.
    pub fn last_shard(&self) -> u16 {
        self.last_shard
    }

    /// The shard that owns `key` of `class`.
    fn shard_of(&self, class: Class, key: &[u8]) -> usize {
        usize::from(self.shard_for(class, key))
    }

    /// Sends one keyed request to its shard and waits for the answer.
    fn keyed(
        &mut self,
        opcode: Opcode,
        class: Class,
        key: &[u8],
        value: &[u8],
        ttl_s: u32,
    ) -> io::Result<Reply> {
        if !fits_frame(key, value) {
            return Err(invalid_input("request is larger than one frame"));
        }
        let shard = self.shard_of(class, key);
        self.last_shard = shard as u16;
        let conn = &mut self.conns[shard];
        let id = conn.io.take_req_id()?;
        conn.call_parts(opcode, class, id, ttl_s, key, value)
    }

    /// `Ok(Ok(Some(value)))` for `OK`, `Ok(Ok(None))` for `NOT_FOUND`,
    /// `Ok(Err(status))` for any other status.
    pub fn get(&mut self, class: Class, key: &[u8]) -> io::Result<Result<Option<Vec<u8>>, Status>> {
        let reply = self.keyed(Opcode::Get, class, key, &[], 0)?;
        Ok(match reply.status {
            Status::Ok => Ok(Some(reply.payload)),
            Status::NotFound => Ok(None),
            other => Err(other),
        })
    }

    /// `Ok(Ok(()))` for `OK`, `Ok(Err(status))` for any other status.
    pub fn put(
        &mut self,
        class: Class,
        key: &[u8],
        value: &[u8],
        ttl_s: u32,
    ) -> io::Result<Result<(), Status>> {
        let reply = self.keyed(Opcode::Put, class, key, value, ttl_s)?;
        Ok(ok_or_status(reply.status))
    }

    /// `Ok(Ok(()))` for `OK`, `Ok(Err(status))` for any other status.
    pub fn delete(&mut self, class: Class, key: &[u8]) -> io::Result<Result<(), Status>> {
        let reply = self.keyed(Opcode::Delete, class, key, &[], 0)?;
        Ok(ok_or_status(reply.status))
    }

    /// The counters of `shard` as text. A shard that does not exist, a status
    /// other than `OK`, or a payload that is not UTF-8, is an error.
    pub fn stats(&mut self, shard: u16) -> io::Result<String> {
        if shard >= self.nshards {
            return Err(invalid_input(format!(
                "shard {shard} does not exist ({} shards)",
                self.nshards
            )));
        }
        let conn = &mut self.conns[usize::from(shard)];
        let id = conn.io.take_req_id()?;
        let reply = conn.call_parts(Opcode::Stats, Class::Cache, id, 0, &[], &[])?;
        if reply.status != Status::Ok {
            return Err(io::Error::other(format!(
                "STATS answered {:?}",
                reply.status
            )));
        }
        String::from_utf8(reply.payload).map_err(|_| invalid_data("STATS payload is not UTF-8"))
    }

    /// Starts a batch of requests that `finish` sends together, reusing each
    /// shard connection's write buffer.
    pub fn pipeline(&mut self) -> Pipeline<'_> {
        for conn in &mut self.conns {
            conn.wbuf.clear();
            conn.pipe_items.clear();
        }
        Pipeline {
            client: self,
            count: 0,
            last_shard: 0,
            oversized: false,
        }
    }
}

fn ok_or_status(status: Status) -> Result<(), Status> {
    if status == Status::Ok {
        Ok(())
    } else {
        Err(status)
    }
}

/// A batch of requests sent in groups of at most `CONN_PENDING_MAX` (1024)
/// per connection, draining each group before sending the next
/// (`docs/protocol.md` section 5 rule 4).
pub struct Pipeline<'a> {
    client: &'a mut Client,
    count: usize,
    last_shard: u16,
    /// A request did not fit one frame; `finish` then fails without sending.
    oversized: bool,
}

impl Drop for Pipeline<'_> {
    fn drop(&mut self) {
        for conn in &mut self.client.conns {
            conn.wbuf.clear();
            conn.pipe_items.clear();
        }
    }
}

impl Pipeline<'_> {
    fn add(&mut self, opcode: Opcode, class: Class, key: &[u8], value: &[u8], ttl_s: u32) -> usize {
        let pos = self.count;
        self.count += 1;
        let shard = self.client.shard_of(class, key);
        self.last_shard = shard as u16;
        if self.oversized || !fits_frame(key, value) {
            self.oversized = true;
            return pos;
        }
        let conn = &mut self.client.conns[shard];
        let frame_start = conn.wbuf.len();
        // Placeholder req_id (0) is patched in place once preflight checks pass.
        encode_request_parts(opcode, class, 0, ttl_s, key, value, &mut conn.wbuf);
        conn.pipe_items.push(PipeItem {
            pos,
            frame_start,
            received: false,
        });
        pos
    }

    /// The shard that owns the request most recently added to this pipeline.
    pub fn last_shard(&self) -> u16 {
        self.last_shard
    }

    /// Queues a GET; returns its position in the batch.
    pub fn get(&mut self, class: Class, key: &[u8]) -> usize {
        self.add(Opcode::Get, class, key, &[], 0)
    }

    /// Queues a PUT; returns its position in the batch.
    pub fn put(&mut self, class: Class, key: &[u8], value: &[u8], ttl_s: u32) -> usize {
        self.add(Opcode::Put, class, key, value, ttl_s)
    }

    /// Queues a DELETE; returns its position in the batch.
    pub fn delete(&mut self, class: Class, key: &[u8]) -> usize {
        self.add(Opcode::Delete, class, key, &[], 0)
    }

    /// Sends at most one group of 1024 requests per shard in each round.
    /// Checks every participating connection before sending, starts the writes
    /// to all participating shards, and drains the round before starting the
    /// next one. Matches replies by `req_id` and returns them in queue order.
    ///
    /// If a preflight check fails, no request in that round is sent. If a
    /// write fails while starting a round, groups after it in shard order
    /// are not started. Requests in started groups may have reached the
    /// server, including requests in the group whose write failed. A write
    /// with a valid `OK` reply took effect, a write with a valid error status
    /// had no effect, and a sent write without a valid reply has an unknown
    /// outcome. All earlier rounds were drained. No later round is sent.
    /// The returned I/O error does not include the partial results.
    pub fn finish(self) -> io::Result<Vec<Reply>> {
        self.finish_with(|_| {})
    }

    /// [`Pipeline::finish`] that calls `on_reply` with the position of each
    /// request as soon as its reply has been read.
    ///
    /// Within each round, sockets are drained sequentially in shard order
    /// (`0..nshards`) because `emberkv-client` uses blocking `std::net` sockets
    /// with no `unsafe` or polling dependency. On a single-shard store there is
    /// no cross-shard waiting. On a multi-shard store, if a lower-numbered
    /// shard stalls, replies that are already ready on a higher-numbered shard
    /// are read and passed to `on_reply` only after the lower-numbered shard
    /// finishes draining, so timestamps recorded in `on_reply` include that
    /// client-side shard-order waiting. The callback also sees replies drained
    /// from healthy connections in a round that fails.
    pub fn finish_with(self, mut on_reply: impl FnMut(usize)) -> io::Result<Vec<Reply>> {
        if self.oversized {
            return Err(invalid_input("a request is larger than one frame"));
        }
        let total = self.count;
        if total == 0 {
            return Ok(Vec::new());
        }
        let conns = &mut self.client.conns;
        for conn in conns.iter() {
            if !conn.pipe_items.is_empty() && !conn.io.has_ids_for(conn.pipe_items.len()) {
                return Err(request_ids_exhausted());
            }
        }
        let rounds = conns
            .iter()
            .map(|conn| conn.pipe_items.len().div_ceil(PIPELINE_BATCH_MAX))
            .max()
            .unwrap_or(0);
        let mut replies = vec![
            Reply {
                status: Status::Ok,
                payload: Vec::new(),
            };
            total
        ];
        for round in 0..rounds {
            let start = round * PIPELINE_BATCH_MAX;
            let end_limit = start + PIPELINE_BATCH_MAX;
            for conn in conns.iter_mut() {
                if start < conn.pipe_items.len() {
                    conn.io.guarded(ConnIo::ensure_idle)?;
                }
            }
            for conn in conns.iter_mut() {
                if start < conn.pipe_items.len() {
                    let end = end_limit.min(conn.pipe_items.len());
                    conn.round_base_id = conn.io.next_req_id;
                    for item in &mut conn.pipe_items[start..end] {
                        let id = conn.io.take_req_id()?;
                        item.received = false;
                        let off = item.frame_start + 8;
                        conn.wbuf[off..off + 4].copy_from_slice(&id.to_le_bytes());
                    }
                }
            }

            thread::scope(|scope| {
                let mut in_flight = Vec::with_capacity(conns.len());
                let mut failed = None;
                for conn in conns.iter_mut() {
                    if start >= conn.pipe_items.len() {
                        continue;
                    }
                    let end = end_limit.min(conn.pipe_items.len());
                    let byte_start = conn.pipe_items[start].frame_start;
                    let byte_end = if end < conn.pipe_items.len() {
                        conn.pipe_items[end].frame_start
                    } else {
                        conn.wbuf.len()
                    };
                    let out = &conn.wbuf[byte_start..byte_end];
                    let group = &mut conn.pipe_items[start..end];
                    let base_id = conn.round_base_id;
                    let io = &mut conn.io;
                    match io.start_group(scope, out, spawn_pipeline_writer) {
                        Ok(writer) => in_flight.push(InFlightGroup {
                            io,
                            base_id,
                            group,
                            writer,
                            complete: false,
                        }),
                        Err(err) => {
                            failed = Some(err);
                            break;
                        }
                    }
                }
                // Drain every started connection that can still be used.
                for group in in_flight {
                    if let Err(err) = group.drain(&mut replies, &mut on_reply) {
                        failed.get_or_insert(err);
                    }
                }
                failed.map_or(Ok(()), Err)
            })?;
        }
        Ok(replies)
    }
}

#[cfg(test)]
#[path = "../../emberkv-server/tests/support/ports.rs"]
mod test_ports;

#[cfg(test)]
mod tests {
    use super::*;
    use emberkv_proto::{encode_response, parse_request, RequestFrame};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    /// What a fake shard saw, in arrival order.
    type Seen = Arc<Mutex<Vec<RequestFrame>>>;

    /// How a fake shard answers a request that is not `HELLO`.
    #[derive(Clone, Copy)]
    enum Mode {
        /// `OK` with the key as payload (a GET shows which key it was).
        Echo,
        /// Hold answers until `n` are ready, then send them backwards.
        Reverse(usize),
        /// This status, empty payload.
        Fixed(Status),
        /// `OK`, but with a wrong `req_id`.
        WrongId,
        /// `OK`; `STATS` carries these bytes.
        StatsBytes(&'static [u8]),
    }

    struct Fake {
        seen: Seen,
        port: u16,
    }

    fn hello_payload(proto_ver: u32, shard_id: u16, nshards: u16, seed: u64) -> Vec<u8> {
        let mut v = Vec::new();
        Hello {
            proto_ver,
            shard_id,
            nshards,
            hash_seed: seed,
            key_max: 255,
            val_max: 8192,
        }
        .encode(&mut v);
        v
    }

    /// Serves one connection on `listener`, answering `HELLO` with `hello`.
    fn serve(listener: TcpListener, hello: Vec<u8>, mode: Mode) -> Fake {
        let port = listener.local_addr().expect("addr").port();
        let seen: Seen = Arc::default();
        let log = Arc::clone(&seen);
        thread::spawn(move || {
            let Ok((mut s, _)) = listener.accept() else {
                return;
            };
            let mut buf = Vec::new();
            let mut held: Vec<ResponseFrame> = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                while let Parsed::Frame { frame, consumed } = parse_request(&buf) {
                    buf.drain(..consumed);
                    let req = frame.expect("well-formed request");
                    log.lock().expect("lock").push(req.clone());
                    let mut resp = ResponseFrame {
                        status: Status::Ok,
                        req_id: req.req_id,
                        payload: Vec::new(),
                    };
                    match (req.opcode, mode) {
                        (Opcode::Hello, _) => resp.payload = hello.clone(),
                        (_, Mode::Fixed(st)) => resp.status = st,
                        (_, Mode::WrongId) => resp.req_id = req.req_id.wrapping_add(1000),
                        (Opcode::Stats, Mode::StatsBytes(b)) => resp.payload = b.to_vec(),
                        (Opcode::Stats, _) => resp.payload = b"get_cache=0\n".to_vec(),
                        (_, Mode::Reverse(n)) => {
                            resp.payload = req.key.clone();
                            held.push(resp);
                            if held.len() == n {
                                let mut out = Vec::new();
                                for r in held.drain(..).rev() {
                                    encode_response(&r, &mut out);
                                }
                                s.write_all(&out).expect("write");
                            }
                            continue;
                        }
                        (_, _) => resp.payload = req.key.clone(),
                    }
                    let mut out = Vec::new();
                    encode_response(&resp, &mut out);
                    s.write_all(&out).expect("write");
                }
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
        });
        Fake { seen, port }
    }

    fn listener() -> TcpListener {
        TcpListener::bind("127.0.0.1:0").expect("bind")
    }

    fn one_shard(mode: Mode) -> (Fake, Client) {
        let fake = serve(listener(), hello_payload(PROTO_VER, 0, 1, 0), mode);
        let c = Client::connect("127.0.0.1", fake.port).expect("connect");
        (fake, c)
    }

    #[test]
    fn get_maps_statuses_to_the_three_outcomes() {
        for (st, want) in [
            (Status::NotFound, Ok(None)),
            (Status::ErrBadRequest, Err(Status::ErrBadRequest)),
            (Status::ErrCorrupt, Err(Status::ErrCorrupt)),
        ] {
            let (_f, mut c) = one_shard(Mode::Fixed(st));
            assert_eq!(c.get(Class::Cache, b"k").expect("io"), want);
        }
        let (_f, mut c) = one_shard(Mode::Echo);
        assert_eq!(
            c.get(Class::Cache, b"abc").expect("io"),
            Ok(Some(b"abc".to_vec()))
        );
    }

    #[test]
    fn put_and_delete_map_ok_and_every_other_status() {
        let (_f, mut c) = one_shard(Mode::Echo);
        assert_eq!(c.put(Class::Cache, b"k", b"v", 0).expect("io"), Ok(()));
        assert_eq!(c.delete(Class::Cache, b"k").expect("io"), Ok(()));
        for st in [Status::NotFound, Status::ErrFull, Status::ErrTooLarge] {
            let (_f, mut c) = one_shard(Mode::Fixed(st));
            assert_eq!(c.put(Class::Cache, b"k", b"v", 0).expect("io"), Err(st));
            assert_eq!(c.delete(Class::Cache, b"k").expect("io"), Err(st));
        }
    }

    #[test]
    fn requests_carry_opcode_class_key_value_and_ttl() {
        let (f, mut c) = one_shard(Mode::Echo);
        c.put(Class::Durable, b"key", b"value", 77)
            .expect("io")
            .expect("ok");
        c.get(Class::Cache, b"key").expect("io").expect("ok");
        c.delete(Class::Durable, b"key").expect("io").expect("ok");
        let seen = f.seen.lock().expect("lock");
        let put = &seen[1];
        assert_eq!(
            (
                put.opcode,
                put.class,
                put.ttl_s,
                &put.key[..],
                &put.value[..]
            ),
            (Opcode::Put, Class::Durable, 77, &b"key"[..], &b"value"[..])
        );
        assert_eq!((seen[2].opcode, seen[2].class), (Opcode::Get, Class::Cache));
        assert_eq!(seen[2].ttl_s, 0);
        assert_eq!(
            (seen[3].opcode, seen[3].class),
            (Opcode::Delete, Class::Durable)
        );
        assert!(seen[1].req_id != seen[2].req_id && seen[2].req_id != seen[3].req_id);
    }

    #[test]
    fn connect_rejects_a_foreign_protocol_a_bad_hello_and_a_dead_port() {
        for bad in [
            hello_payload(PROTO_VER + 1, 0, 1, 0),
            hello_payload(PROTO_VER, 0, 0, 0),
            hello_payload(PROTO_VER, 1, 2, 0),
            b"short".to_vec(),
        ] {
            let f = serve(listener(), bad, Mode::Echo);
            assert!(Client::connect("127.0.0.1", f.port).is_err());
        }
        // Keep a port bound with an outgoing connection so nobody listens on it.
        let sink = listener();
        let socket = TcpStream::connect(sink.local_addr().expect("addr")).expect("connect to sink");
        let port = socket.local_addr().expect("addr").port();
        let err = Client::connect("127.0.0.1", port).err().expect("dead port");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[test]
    fn stats_checks_the_shard_and_the_answer() {
        let (_f, mut c) = one_shard(Mode::Echo);
        assert_eq!(c.stats(0).expect("stats"), "get_cache=0\n");
        assert_eq!(
            c.stats(1).expect_err("no shard 1").kind(),
            io::ErrorKind::InvalidInput
        );
        let (_f, mut c) = one_shard(Mode::Fixed(Status::ErrNotReady));
        assert!(c.stats(0).is_err());
        let (_f, mut c) = one_shard(Mode::StatsBytes(&[0xFF, 0xFE]));
        assert_eq!(
            c.stats(0).expect_err("not utf-8").kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn pipeline_matches_by_req_id_and_returns_the_added_order() {
        // Answers come back in reverse order, payload = key.
        let (_f, mut c) = one_shard(Mode::Reverse(3));
        let mut p = c.pipeline();
        assert_eq!(p.get(Class::Cache, b"one"), 0);
        assert_eq!(p.put(Class::Cache, b"two", b"v", 5), 1);
        assert_eq!(p.delete(Class::Cache, b"three"), 2);
        let r = p.finish().expect("finish");
        let payloads: Vec<&[u8]> = r.iter().map(|r| &r.payload[..]).collect();
        assert_eq!(payloads, [&b"one"[..], b"two", b"three"]);
        assert!(r.iter().all(|r| r.status == Status::Ok));
        // An empty batch is fine and sends nothing.
        assert_eq!(c.pipeline().finish().expect("empty"), Vec::new());
    }

    #[test]
    fn a_wrong_req_id_is_an_error_and_poisons_the_connection() {
        let (_f, mut c) = one_shard(Mode::WrongId);
        let e = c.get(Class::Cache, b"k").expect_err("mismatch");
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        let e = c.get(Class::Cache, b"k").expect_err("poisoned");
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);
        let (_f, mut c) = one_shard(Mode::WrongId);
        let mut p = c.pipeline();
        p.get(Class::Cache, b"k");
        assert_eq!(
            p.finish().expect_err("mismatch").kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn a_closed_connection_is_an_error() {
        let l = listener();
        let port = l.local_addr().expect("addr").port();
        thread::spawn(move || {
            let (mut s, _) = l.accept().expect("accept");
            let mut chunk = [0u8; 4096];
            let n = s.read(&mut chunk).expect("read");
            let Parsed::Frame { frame, .. } = parse_request(&chunk[..n]) else {
                panic!("HELLO expected");
            };
            let req = frame.expect("ok");
            let mut out = Vec::new();
            encode_response(
                &ResponseFrame {
                    status: Status::Ok,
                    req_id: req.req_id,
                    payload: hello_payload(PROTO_VER, 0, 1, 0),
                },
                &mut out,
            );
            s.write_all(&out).expect("write");
            // Dropped here: the connection closes before any other answer.
        });
        let mut c = Client::connect("127.0.0.1", port).expect("connect");
        let e = c.get(Class::Cache, b"k").expect_err("closed");
        assert!(
            matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
            ),
            "{e:?}"
        );
    }

    #[test]
    fn a_request_larger_than_a_frame_is_refused_before_sending() {
        let (f, mut c) = one_shard(Mode::Echo);
        let big = vec![0u8; FRAME_REQ_MAX as usize];
        assert_eq!(
            c.put(Class::Cache, b"k", &big, 0)
                .expect_err("too big")
                .kind(),
            io::ErrorKind::InvalidInput
        );
        let mut p = c.pipeline();
        p.put(Class::Cache, b"k", &big, 0);
        assert_eq!(
            p.finish().expect_err("too big").kind(),
            io::ErrorKind::InvalidInput
        );
        // Only HELLO went out, and the connection still works.
        assert_eq!(f.seen.lock().expect("lock").len(), 1);
        assert!(c.get(Class::Cache, b"k").is_ok());
        // The largest frame that fits, and one byte more.
        let max = vec![1u8; (FRAME_REQ_MAX - FRAME_REQ_MIN) as usize - 1];
        assert!(fits_frame(b"k", &max));
        assert!(!fits_frame(b"kk", &max));
    }

    #[test]
    fn commands_are_routed_to_the_shard_the_hash_names() {
        let (listeners, base) = test_ports::bind_consecutive(2);
        let [l0, l1] = listeners.try_into().expect("two listeners");
        let seed = 12345;
        let f0 = serve(l0, hello_payload(PROTO_VER, 0, 2, seed), Mode::Echo);
        let f1 = serve(l1, hello_payload(PROTO_VER, 1, 2, seed), Mode::Echo);
        let mut c = Client::connect("127.0.0.1", base).expect("connect");
        let keys: Vec<Vec<u8>> = (0..40u32).map(|i| i.to_le_bytes().to_vec()).collect();
        let shard_of = |k: &[u8]| usize::from(KeyHash(key_hash(seed, 0, k)).shard(2));
        let mut p = c.pipeline();
        for k in &keys {
            p.get(Class::Cache, k);
        }
        let replies = p.finish().expect("finish");
        for (r, k) in replies.iter().zip(&keys) {
            assert_eq!(&r.payload, k);
        }
        let mine = |s: usize| -> Vec<Vec<u8>> {
            keys.iter().filter(|k| shard_of(k) == s).cloned().collect()
        };
        assert!(!mine(0).is_empty() && !mine(1).is_empty());
        let got = |f: &Fake| -> Vec<Vec<u8>> {
            let seen = f.seen.lock().expect("lock");
            seen.iter()
                .filter(|r| r.opcode == Opcode::Get)
                .map(|r| r.key.clone())
                .collect()
        };
        assert_eq!(got(&f0), mine(0));
        assert_eq!(got(&f1), mine(1));
        // STATS goes to the shard asked for; single commands route too.
        c.stats(1).expect("stats 1");
        assert_eq!(
            f1.seen.lock().expect("lock").last().map(|r| r.opcode),
            Some(Opcode::Stats)
        );
        let k = &keys[0];
        c.put(Class::Cache, k, b"v", 0).expect("io").expect("ok");
        let target = if shard_of(k) == 0 { &f0 } else { &f1 };
        assert_eq!(
            target.seen.lock().expect("lock").last().map(|r| r.opcode),
            Some(Opcode::Put)
        );
    }

    #[test]
    fn review_hello_constants() {
        let mut accepted = Vec::new();
        for offset in [16, 18, 20] {
            let mut hello = hello_payload(PROTO_VER, 0, 1, 0);
            hello[offset] ^= 1;
            let fake = serve(listener(), hello, Mode::Echo);
            if Client::connect("127.0.0.1", fake.port).is_ok() {
                accepted.push(offset);
            }
        }
        assert!(accepted.is_empty(), "accepted invalid offsets {accepted:?}");
    }

    fn review_pair() -> (Client, TcpStream) {
        let l = listener();
        let stream = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_millis(200)))
            .unwrap();
        let peer = l.accept().unwrap().0;
        let client = Client {
            hash_seed: 0,
            nshards: 1,
            last_shard: 0,
            conns: vec![Conn::new(stream).unwrap()],
        };
        (client, peer)
    }

    fn review_reply(id: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        encode_response(
            &ResponseFrame {
                req_id: id,
                status: Status::Ok,
                payload: b"first".to_vec(),
            },
            &mut bytes,
        );
        bytes
    }

    #[test]
    fn pipeline_checks_every_shard_for_eof_before_sending() {
        let (mut client, mut first_peer) = review_pair();
        let (mut second, second_peer) = review_pair();
        let mut conn = second.conns.pop().unwrap();
        conn.io.idle_after_request = true;
        second_peer.shutdown(Shutdown::Write).unwrap();
        assert_eq!(conn.io.stream.peek(&mut [0]).unwrap(), 0);
        client.conns.push(conn);
        client.nshards = 2;

        let first = thread::spawn(move || {
            let mut frame = [0; 18];
            let n = first_peer.read(&mut frame).unwrap();
            if n != 0 {
                first_peer.write_all(&review_reply(1)).unwrap();
            }
            n
        });
        let keys: Vec<_> = (0..2)
            .map(|shard| {
                (0..=255)
                    .map(|byte| [byte])
                    .find(|key| client.shard_of(Class::Durable, key) == shard)
                    .unwrap()
            })
            .collect();
        let mut batch = client.pipeline();
        for key in keys {
            batch.put(Class::Durable, &key, b"v", 0);
        }
        let err = batch.finish().unwrap_err();
        drop(client);
        assert_eq!(first.join().unwrap(), 0, "sent bytes to the first shard");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn request_ids_do_not_wrap_on_the_same_connection() {
        let (mut client, mut peer) = review_pair();
        client.conns[0].io.next_req_id = u32::MAX - 1;
        peer.write_all(&[review_reply(u32::MAX - 1), review_reply(u32::MAX)].concat())
            .unwrap();
        let mut batch = client.pipeline();
        batch.get(Class::Cache, b"first");
        batch.get(Class::Cache, b"last");
        assert_eq!(batch.finish().unwrap().len(), 2);

        let mut batch = client.pipeline();
        batch.get(Class::Cache, b"after wrap");
        assert_eq!(
            batch.finish().unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(
            client.get(Class::Cache, b"after wrap").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        drop(client);
        let mut received = Vec::new();
        peer.read_to_end(&mut received).unwrap();
        assert_eq!(received.len(), 16 + b"first".len() + 16 + b"last".len());
    }

    #[test]
    fn small_frames_are_split_at_the_per_connection_limit() {
        use std::time::Duration;

        const LIMIT: u32 = 1024;
        let (mut client, mut peer) = review_pair();
        client.conns[0]
            .io
            .stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let worker = thread::spawn(move || {
            let mut frame = [0; 17];
            let mut replies = Vec::new();
            for id in 1..=LIMIT {
                peer.read_exact(&mut frame).unwrap();
                assert_eq!(u32::from_le_bytes(frame[8..12].try_into().unwrap()), id);
                replies.extend(review_reply(id));
            }
            // Withhold the replies while checking that the next group has
            // not been sent. An unsplit batch writes all 1025 small frames.
            peer.set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            assert!(matches!(
                peer.peek(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ));
            peer.write_all(&replies).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            peer.read_exact(&mut frame).unwrap();
            let id = u32::from_le_bytes(frame[8..12].try_into().unwrap());
            // Not the next number: a round is an exchange of its own.
            assert!((LIMIT + 2..=LIMIT + 1 + ID_SKIP_MAX).contains(&id), "{id}");
            peer.write_all(&review_reply(id)).unwrap();
        });
        let mut batch = client.pipeline();
        for _ in 0..=LIMIT {
            batch.get(Class::Cache, b"k");
        }
        let replies = batch.finish();
        worker.join().unwrap();
        assert_eq!(replies.unwrap().len(), LIMIT as usize + 1);
    }

    #[test]
    fn both_shards_receive_their_first_group_before_any_reply() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (mut client, peer0) = review_pair();
        let (mut second, peer1) = review_pair();
        client.conns.append(&mut second.conns);
        client.nshards = 2;
        let keys: Vec<_> = (0..2)
            .map(|shard| {
                (0..=255)
                    .map(|byte| [byte])
                    .find(|key| client.shard_of(Class::Cache, key) == shard)
                    .unwrap()
            })
            .collect();
        let timeout = Duration::from_secs(15);
        for conn in &client.conns {
            conn.io.stream.set_read_timeout(Some(timeout)).unwrap();
        }
        // Each first group exceeds DIRECT_WRITE_MAX. Both peers withhold every
        // reply until both groups have arrived in full.
        let value = [0u8; 2048];
        let (tx0, rx0) = mpsc::channel();
        let (tx1, rx1) = mpsc::channel();
        let workers = [(peer0, tx0, rx1), (peer1, tx1, rx0)].map(|(mut peer, sent, other)| {
            peer.set_read_timeout(Some(timeout)).unwrap();
            let mut frame = [0; 17 + 2048];
            thread::spawn(move || {
                let mut replies = Vec::new();
                for id in 1..=PIPELINE_BATCH_MAX as u32 {
                    peer.read_exact(&mut frame).unwrap();
                    assert_eq!(u32::from_le_bytes(frame[8..12].try_into().unwrap()), id);
                    replies.extend(review_reply(id));
                }
                sent.send(()).unwrap();
                other.recv_timeout(timeout).unwrap();
                peer.write_all(&replies).unwrap();
                peer.read_exact(&mut frame).unwrap();
                let id = u32::from_le_bytes(frame[8..12].try_into().unwrap());
                let next = PIPELINE_BATCH_MAX as u32 + 1;
                assert!((next + 1..=next + ID_SKIP_MAX).contains(&id), "{id}");
                peer.write_all(&review_reply(id)).unwrap();
            })
        });
        let mut batch = client.pipeline();
        for _ in 0..=PIPELINE_BATCH_MAX {
            for key in &keys {
                batch.put(Class::Cache, key, &value, 0);
            }
        }
        let mut seen = Vec::new();
        let replies = batch.finish_with(|pos| seen.push(pos)).unwrap();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(replies.len(), 2 * (PIPELINE_BATCH_MAX + 1));
        let first_round = 2 * PIPELINE_BATCH_MAX;
        assert!(seen[..first_round].iter().all(|&pos| pos < first_round));
        assert_eq!(seen[first_round..], [first_round, first_round + 1]);
    }

    #[test]
    fn invalid_response_length_shuts_down_the_socket() {
        for (batch, length) in [(false, 0u32), (true, u32::MAX)] {
            let (mut client, mut peer) = review_pair();
            peer.set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            peer.write_all(&length.to_le_bytes()).unwrap();
            let error = if batch {
                let mut pipe = client.pipeline();
                pipe.get(Class::Cache, b"k");
                pipe.finish().unwrap_err()
            } else {
                client.get(Class::Cache, b"k").unwrap_err()
            };
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            let mut request = [0; 17];
            peer.read_exact(&mut request).unwrap();
            assert_eq!(peer.read(&mut [0]).unwrap(), 0, "peer must see EOF");
            assert_eq!(
                client.get(Class::Cache, b"k").unwrap_err().kind(),
                io::ErrorKind::BrokenPipe
            );
        }
    }

    #[test]
    fn review_unsolicited_next_id() {
        let (mut client, mut peer) = review_pair();
        let worker = thread::spawn(move || {
            let mut buf = Vec::new();
            for i in 0..2 {
                while !matches!(parse_request(&buf), Parsed::Frame { .. }) {
                    let mut byte = [0];
                    if peer.read_exact(&mut byte).is_err() {
                        return;
                    }
                    buf.push(byte[0]);
                }
                buf.clear();
                if i == 0 {
                    // Both answers precede the second GET. The peer never answers it.
                    peer.write_all(&[review_reply(1), review_reply(2)].concat())
                        .unwrap();
                }
            }
        });
        let mut batch = client.pipeline();
        batch.get(Class::Cache, b"first");
        let first = batch.finish();
        let buffered = client.conns[0].io.buffered_len();
        let second = client.get(Class::Cache, b"second");
        drop(client);
        worker.join().unwrap();
        assert!(
            second.is_err(),
            "first={first:?}, buffered={buffered}, second={second:?}"
        );
    }

    #[test]
    fn review_pipeline_faults() {
        for fault in ["duplicate", "truncated", "missing", "fatal"] {
            let (mut c, mut peer) = review_pair();
            peer.write_all(&review_reply(1)).unwrap();
            match fault {
                "duplicate" => peer.write_all(&review_reply(1)).unwrap(),
                "truncated" => {
                    peer.write_all(&review_reply(2)[..6]).unwrap();
                    peer.shutdown(Shutdown::Write).unwrap();
                }
                "fatal" => peer.write_all(&[0; 4]).unwrap(),
                _ => {}
            }
            let mut p = c.pipeline();
            p.get(Class::Cache, b"a");
            p.get(Class::Cache, b"b");
            let kind = p.finish().unwrap_err().kind();
            match fault {
                "missing" => assert!(matches!(
                    kind,
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                )),
                "truncated" => assert_eq!(kind, io::ErrorKind::UnexpectedEof),
                _ => assert_eq!(kind, io::ErrorKind::InvalidData),
            }
            assert_eq!(
                c.get(Class::Cache, b"c").unwrap_err().kind(),
                io::ErrorKind::BrokenPipe
            );
        }
    }

    #[test]
    fn review_status_and_duplicate_queue() {
        let (f, mut c) = one_shard(Mode::Fixed(Status::ErrWrongShard));
        let mut p = c.pipeline();
        p.get(Class::Cache, b"a");
        p.get(Class::Cache, b"b");
        assert_eq!(p.finish().unwrap().len(), 2);
        assert_eq!(
            c.get(Class::Cache, b"d").unwrap(),
            Err(Status::ErrWrongShard)
        );
        let seen = f.seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        assert!(seen.windows(2).all(|w| w[0].req_id < w[1].req_id));
    }

    #[test]
    fn review_timeout_unblocks_large_writer() {
        let (mut c, _idle_peer) = review_pair();
        let mut p = c.pipeline();
        let value = vec![0; emberkv_hash::VAL_MAX];
        for _ in 0..2048 {
            p.put(Class::Durable, b"k", &value, 0);
        }
        let kind = p.finish().unwrap_err().kind();
        assert!(matches!(
            kind,
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ));
        assert_eq!(
            c.get(Class::Cache, b"k").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn unsolicited_frame_after_batch_end_errors_and_poisons() {
        // Case 1: frame arrives while idle between two single calls.
        let (mut c, mut peer) = review_pair();
        let req_id = c.conns[0].io.next_req_id;
        peer.write_all(&review_reply(req_id)).unwrap();
        assert_eq!(
            c.get(Class::Cache, b"first").unwrap(),
            Ok(Some(b"first".to_vec()))
        );
        // Peer sends an unsolicited reply using the id a sequential client would pick next.
        let next_guess = req_id.wrapping_add(1);
        peer.write_all(&review_reply(next_guess)).unwrap();
        let err = c.get(Class::Cache, b"second").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            c.get(Class::Cache, b"third").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );

        // Case 2: even if a frame races past the idle peek, next_req_id moved off the guess.
        let (mut c, mut peer) = review_pair();
        let req_id = c.conns[0].io.next_req_id;
        peer.write_all(&review_reply(req_id)).unwrap();
        assert_eq!(
            c.get(Class::Cache, b"first").unwrap(),
            Ok(Some(b"first".to_vec()))
        );
        assert_ne!(c.conns[0].io.next_req_id, req_id);
        assert_ne!(c.conns[0].io.next_req_id, req_id.wrapping_add(1));

        // Case 3: trailing bytes already in rbuf at end of a single call poison the connection.
        let (mut c, mut peer) = review_pair();
        let req_id = c.conns[0].io.next_req_id;
        peer.write_all(&[review_reply(req_id), review_reply(req_id + 1)].concat())
            .unwrap();
        assert_eq!(
            c.get(Class::Cache, b"first").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            c.get(Class::Cache, b"second").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );

        // Case 4: unsolicited frame waiting before a pipeline batch fails upfront without writing.
        let (mut c, mut peer) = review_pair();
        let req_id = c.conns[0].io.next_req_id;
        peer.write_all(&review_reply(req_id)).unwrap();
        assert!(c.get(Class::Cache, b"first").is_ok());
        peer.write_all(&review_reply(c.conns[0].io.next_req_id))
            .unwrap();
        let mut p = c.pipeline();
        p.get(Class::Cache, b"second");
        assert_eq!(p.finish().unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            c.get(Class::Cache, b"third").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn pipeline_writer_spawn_failure_returns_io_error_and_poisons() {
        fn failing_spawn<'scope, 'env>(
            _scope: &'scope thread::Scope<'scope, 'env>,
            _writer_stream: TcpStream,
            _out: &'env [u8],
        ) -> io::Result<thread::ScopedJoinHandle<'scope, io::Result<()>>> {
            Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "injected writer thread spawn failure",
            ))
        }

        let (mut c, _peer) = review_pair();
        let out = vec![0u8; DIRECT_WRITE_MAX + 1];
        let err =
            thread::scope(|scope| c.conns[0].start_group(scope, &out, failing_spawn).map(drop))
                .expect_err("spawn failure must return io::Error");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(
            c.get(Class::Cache, b"after").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn client_exposes_nshards_and_shard_for_matching_key_hash() {
        let seed = 0x1234_5678_9ABC_DEF0u64;
        let f = serve(listener(), hello_payload(PROTO_VER, 0, 1, seed), Mode::Echo);
        let c = Client::connect("127.0.0.1", f.port).expect("connect");
        assert_eq!(c.nshards(), 1);
        for class in [Class::Cache, Class::Durable] {
            for k in [b"alpha".as_slice(), b"beta", b"0000000000000000"] {
                let want = KeyHash(key_hash(seed, class.code(), k)).shard(1);
                assert_eq!(c.shard_for(class, k), want);
            }
        }
    }

    #[test]
    fn pipeline_reads_coalesced_and_split_response_frames() {
        use std::time::Duration;

        let (mut c, mut peer) = review_pair();
        c.conns[0]
            .io
            .stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let worker = thread::spawn(move || {
            let mut req_buf = Vec::new();
            let mut chunk = [0u8; 256];
            let mut reqs = Vec::new();
            while reqs.len() < 3 {
                let n = peer.read(&mut chunk).expect("read reqs");
                assert!(n > 0);
                req_buf.extend_from_slice(&chunk[..n]);
                while let Parsed::Frame { frame, consumed } = parse_request(&req_buf) {
                    req_buf.drain(..consumed);
                    reqs.push(frame.expect("valid req"));
                }
            }
            let mut f0 = Vec::new();
            let mut f1 = Vec::new();
            let mut f2 = Vec::new();
            encode_response(
                &ResponseFrame {
                    status: Status::Ok,
                    req_id: reqs[0].req_id,
                    payload: b"alpha".to_vec(),
                },
                &mut f0,
            );
            encode_response(
                &ResponseFrame {
                    status: Status::Ok,
                    req_id: reqs[1].req_id,
                    payload: b"bravo-split".to_vec(),
                },
                &mut f1,
            );
            encode_response(
                &ResponseFrame {
                    status: Status::Ok,
                    req_id: reqs[2].req_id,
                    payload: b"charlie-tail".to_vec(),
                },
                &mut f2,
            );

            // Send frame 0 whole + half of frame 1, then rest of frame 1 + half
            // of frame 2, then rest of frame 2.
            let mid1 = f1.len() / 2;
            let mid2 = f2.len() / 2;
            let mut part1 = f0;
            part1.extend_from_slice(&f1[..mid1]);
            peer.write_all(&part1).expect("write part1");
            thread::sleep(Duration::from_millis(10));

            let mut part2 = f1[mid1..].to_vec();
            part2.extend_from_slice(&f2[..mid2]);
            peer.write_all(&part2).expect("write part2");
            thread::sleep(Duration::from_millis(10));

            peer.write_all(&f2[mid2..]).expect("write part3");

            // Follow-up single GET confirms the reused read buffer stays clean.
            let mut next = Vec::new();
            let req = loop {
                let n = peer.read(&mut chunk).expect("read followup");
                assert!(n > 0);
                next.extend_from_slice(&chunk[..n]);
                if let Parsed::Frame { frame, .. } = parse_request(&next) {
                    break frame.expect("valid followup");
                }
            };
            let mut out = Vec::new();
            encode_response(
                &ResponseFrame {
                    status: Status::Ok,
                    req_id: req.req_id,
                    payload: b"after".to_vec(),
                },
                &mut out,
            );
            peer.write_all(&out).expect("write followup");
        });

        let mut p = c.pipeline();
        p.get(Class::Cache, b"k0");
        p.get(Class::Cache, b"k1");
        p.get(Class::Cache, b"k2");
        let replies = p.finish().expect("split pipeline");
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0].payload, b"alpha");
        assert_eq!(replies[1].payload, b"bravo-split");
        assert_eq!(replies[2].payload, b"charlie-tail");
        assert_eq!(c.conns[0].io.buffered_len(), 0);
        assert_eq!(
            c.get(Class::Cache, b"k3").expect("followup"),
            Ok(Some(b"after".to_vec()))
        );
        worker.join().expect("worker");
    }
}
