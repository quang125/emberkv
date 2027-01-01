//! Synchronous client library with shard routing (`docs/architecture.md`
//! section 17, `docs/protocol.md`).
//!
//! `Client::connect` asks the base port for `nshards` and `hash_seed` with
//! `HELLO`, then keeps one connection per shard (shard `i` listens on
//! `port_base + i`). Every command hashes its key and goes to the shard the
//! hash names. A [`Pipeline`] starts sending to the participating shards in
//! each round before it reads their answers, so the shards work concurrently.

use std::collections::hash_map::RandomState;
use std::collections::BTreeMap;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::thread;

use emberkv_hash::{key_hash, KeyHash, KEY_MAX, VAL_MAX};
use emberkv_proto::{
    encode_request, parse_response, Hello, Opcode, Parsed, RequestFrame, ResponseFrame,
    FRAME_REQ_MAX, FRAME_REQ_MIN, PROTO_VER,
};

pub use emberkv_hash::Class;
pub use emberkv_proto::Status;

/// Bytes read from a socket at a time.
const READ_CHUNK: usize = 64 * 1024;

/// Maximum bytes to try in a nonblocking write on the calling thread before
/// handing the rest to a scoped writer.
const DIRECT_WRITE_MAX: usize = 32 * 1024;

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

/// One connection to one shard. After an I/O or framing error the byte
/// stream can no longer be trusted (a request may be half sent, an answer
/// half read), so the connection refuses every later use.
struct Conn {
    stream: TcpStream,
    /// Bytes received and not yet cut into responses.
    rbuf: Vec<u8>,
    /// The next unused ID, or zero once this connection's ID space is exhausted.
    next_req_id: u32,
    /// True after at least one request/batch has completed on this connection,
    /// enabling the idle-socket unsolicited-bytes check before the next send.
    idle_after_request: bool,
    broken: bool,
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

impl Conn {
    fn new(stream: TcpStream) -> io::Result<Conn> {
        stream.set_nodelay(true)?;
        Ok(Conn {
            stream,
            rbuf: Vec::new(),
            next_req_id: 1,
            idle_after_request: false,
            broken: false,
        })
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
        if !self.rbuf.is_empty() {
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
        if !self.rbuf.is_empty() {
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
    fn guarded<T>(&mut self, f: impl FnOnce(&mut Conn) -> io::Result<T>) -> io::Result<T> {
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
            match parse_response(&self.rbuf) {
                Parsed::Frame { frame, consumed } => {
                    self.rbuf.drain(..consumed);
                    return Ok(frame);
                }
                Parsed::Fatal => return Err(invalid_data("malformed response frame")),
                Parsed::NeedMore => {}
            }
            let start = self.rbuf.len();
            self.rbuf.resize(start + READ_CHUNK, 0);
            let read = loop {
                match self.stream.read(&mut self.rbuf[start..]) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    other => break other,
                }
            };
            let n = match read {
                Ok(n) => n,
                Err(e) => {
                    self.rbuf.truncate(start);
                    return Err(e);
                }
            };
            self.rbuf.truncate(start + n);
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "server closed the connection",
                ));
            }
        }
    }

    /// Sends one request and waits for its answer.
    fn call(&mut self, req: &RequestFrame) -> io::Result<Reply> {
        self.guarded(|c| {
            c.ensure_idle()?;
            let mut out = Vec::new();
            encode_request(req, &mut out);
            c.stream.write_all(&out)?;
            let resp = c.read_response()?;
            if resp.req_id != req.req_id {
                return Err(invalid_data(format!(
                    "response for request {} while waiting for {}",
                    resp.req_id, req.req_id
                )));
            }
            c.finish_exchange()?;
            Ok(Reply {
                status: resp.status,
                payload: resp.payload,
            })
        })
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
        waiting: &mut BTreeMap<u32, usize>,
        replies: &mut [Option<Reply>],
        on_reply: &mut impl FnMut(usize),
    ) -> io::Result<()> {
        while !waiting.is_empty() {
            let resp = self.read_response()?;
            let Some(pos) = waiting.remove(&resp.req_id) else {
                return Err(invalid_data(format!(
                    "unexpected response id {}",
                    resp.req_id
                )));
            };
            replies[pos] = Some(Reply {
                status: resp.status,
                payload: resp.payload,
            });
            on_reply(pos);
        }
        self.finish_exchange()
    }
}

struct InFlightGroup<'a, 'scope> {
    conn: &'a mut Conn,
    waiting: &'a mut BTreeMap<u32, usize>,
    writer: Option<thread::ScopedJoinHandle<'scope, io::Result<()>>>,
    complete: bool,
}

impl InFlightGroup<'_, '_> {
    fn drain(
        mut self,
        replies: &mut [Option<Reply>],
        on_reply: &mut impl FnMut(usize),
    ) -> io::Result<()> {
        let read = self
            .conn
            .guarded(|conn| conn.read_group(self.waiting, replies, on_reply));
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
            self.conn.break_connection();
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
    let id = conn.take_req_id()?;
    let reply = conn.call(&request(Opcode::Hello, Class::Cache, id, 0, &[], &[]))?;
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

fn request(
    opcode: Opcode,
    class: Class,
    req_id: u32,
    ttl_s: u32,
    key: &[u8],
    value: &[u8],
) -> RequestFrame {
    RequestFrame {
        opcode,
        class,
        req_id,
        ttl_s,
        key: key.to_vec(),
        value: value.to_vec(),
    }
}

/// A synchronous connection set to a store.
pub struct Client {
    hash_seed: u64,
    nshards: u16,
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
        let h = KeyHash(key_hash(self.hash_seed, class.code(), key));
        h.shard(self.nshards)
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
        let conn = &mut self.conns[shard];
        let id = conn.take_req_id()?;
        conn.call(&request(opcode, class, id, ttl_s, key, value))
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
        let id = conn.take_req_id()?;
        let reply = conn.call(&request(Opcode::Stats, Class::Cache, id, 0, &[], &[]))?;
        if reply.status != Status::Ok {
            return Err(io::Error::other(format!(
                "STATS answered {:?}",
                reply.status
            )));
        }
        String::from_utf8(reply.payload).map_err(|_| invalid_data("STATS payload is not UTF-8"))
    }

    /// Starts a batch of requests that `finish` sends together.
    pub fn pipeline(&mut self) -> Pipeline<'_> {
        Pipeline {
            client: self,
            queued: Vec::new(),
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

/// A request waiting in a [`Pipeline`].
struct Queued {
    shard: usize,
    /// The request; `req_id` is taken when its group is sent. `None` if it
    /// does not fit one frame.
    frame: Option<RequestFrame>,
}

/// A batch of requests sent in groups of at most `CONN_PENDING_MAX` (1024)
/// per connection, draining each group before sending the next
/// (`docs/protocol.md` section 5 rule 4).
pub struct Pipeline<'a> {
    client: &'a mut Client,
    queued: Vec<Queued>,
    /// A request did not fit one frame; `finish` then fails without sending.
    oversized: bool,
}

impl Pipeline<'_> {
    fn add(&mut self, opcode: Opcode, class: Class, key: &[u8], value: &[u8], ttl_s: u32) -> usize {
        let position = self.queued.len();
        let shard = self.client.shard_of(class, key);
        let frame = fits_frame(key, value).then(|| request(opcode, class, 0, ttl_s, key, value));
        self.oversized |= frame.is_none();
        self.queued.push(Queued { shard, frame });
        position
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
    /// request as soon as its reply has been read. Within each round, replies
    /// are read in shard order. The callback also sees replies drained from
    /// healthy connections in a round that fails.
    pub fn finish_with(self, mut on_reply: impl FnMut(usize)) -> io::Result<Vec<Reply>> {
        if self.oversized {
            return Err(invalid_input("a request is larger than one frame"));
        }
        let Pipeline {
            client, mut queued, ..
        } = self;
        if queued.is_empty() {
            return Ok(Vec::new());
        }
        let mut batches: Vec<Vec<usize>> = vec![Vec::new(); client.conns.len()];
        for (pos, q) in queued.iter().enumerate() {
            batches[q.shard].push(pos);
        }
        for (conn, batch) in client.conns.iter().zip(&batches) {
            if !batch.is_empty() && !conn.has_ids_for(batch.len()) {
                return Err(request_ids_exhausted());
            }
        }
        let rounds = batches
            .iter()
            .map(|batch| batch.len().div_ceil(PIPELINE_BATCH_MAX))
            .max()
            .unwrap_or(0);
        let mut replies: Vec<Option<Reply>> = vec![None; queued.len()];
        for round in 0..rounds {
            let start = round * PIPELINE_BATCH_MAX;
            let end = start + PIPELINE_BATCH_MAX;
            let mut groups = Vec::with_capacity(batches.len());
            for (conn, batch) in client.conns.iter_mut().zip(&batches) {
                let mut out = Vec::new();
                let mut waiting = BTreeMap::new();
                if start < batch.len() {
                    conn.guarded(Conn::ensure_idle)?;
                    for &pos in &batch[start..end.min(batch.len())] {
                        let Some(frame) = queued[pos].frame.as_mut() else {
                            return Err(invalid_input("a request is larger than one frame"));
                        };
                        frame.req_id = conn.take_req_id()?;
                        encode_request(frame, &mut out);
                        if waiting.insert(frame.req_id, pos).is_some() {
                            return Err(invalid_input("batch reuses a request id"));
                        }
                    }
                }
                groups.push((out, waiting));
            }

            thread::scope(|scope| {
                let mut in_flight = Vec::new();
                let mut failed = None;
                for (conn, (out, waiting)) in client.conns.iter_mut().zip(&mut groups) {
                    if waiting.is_empty() {
                        continue;
                    }
                    match conn.start_group(scope, out, spawn_pipeline_writer) {
                        Ok(writer) => in_flight.push(InFlightGroup {
                            conn,
                            waiting,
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
        replies
            .into_iter()
            .map(|r| r.ok_or_else(|| invalid_data("a request got no answer")))
            .collect()
    }
}

#[cfg(test)]
#[path = "../../emberkv-server/tests/support/ports.rs"]
mod test_ports;

#[cfg(test)]
mod tests {
    use super::*;
    use emberkv_proto::{encode_response, parse_request};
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
        conn.idle_after_request = true;
        second_peer.shutdown(Shutdown::Write).unwrap();
        assert_eq!(conn.stream.peek(&mut [0]).unwrap(), 0);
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
        client.conns[0].next_req_id = u32::MAX - 1;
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
            conn.stream.set_read_timeout(Some(timeout)).unwrap();
        }
        // Each first group exceeds DIRECT_WRITE_MAX. Both peers withhold every
        // reply until both groups have arrived in full.
        let value = [0u8; 128];
        let (tx0, rx0) = mpsc::channel();
        let (tx1, rx1) = mpsc::channel();
        let workers = [(peer0, tx0, rx1), (peer1, tx1, rx0)].map(|(mut peer, sent, other)| {
            peer.set_read_timeout(Some(timeout)).unwrap();
            let mut frame = [0; 17 + 128];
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
        let buffered = client.conns[0].rbuf.len();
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
        let req_id = c.conns[0].next_req_id;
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
        let req_id = c.conns[0].next_req_id;
        peer.write_all(&review_reply(req_id)).unwrap();
        assert_eq!(
            c.get(Class::Cache, b"first").unwrap(),
            Ok(Some(b"first".to_vec()))
        );
        assert_ne!(c.conns[0].next_req_id, req_id);
        assert_ne!(c.conns[0].next_req_id, req_id.wrapping_add(1));

        // Case 3: trailing bytes already in rbuf at end of a single call poison the connection.
        let (mut c, mut peer) = review_pair();
        let req_id = c.conns[0].next_req_id;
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
        let req_id = c.conns[0].next_req_id;
        peer.write_all(&review_reply(req_id)).unwrap();
        assert!(c.get(Class::Cache, b"first").is_ok());
        peer.write_all(&review_reply(c.conns[0].next_req_id))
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
}
