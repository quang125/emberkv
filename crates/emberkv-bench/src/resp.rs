//! Blocking RESP2 client over TCP (`std::net::TcpStream`) for benchmarking
//! Redis, Valkey, and other RESP2 servers alongside `emberkv` with one load
//! generator.
//!
//! Uses `TCP_NODELAY` and the same blocking socket timeout policy (no read or
//! write timeout) as `emberkv-client`. Encodes commands directly into a reused
//! write buffer so per-request allocation stays minimal, and parses replies
//! incrementally within a bounded read buffer that rejects oversized bulk
//! strings and malformed lines without panicking.

use std::borrow::Cow;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::thread;

use emberkv_hash::VAL_MAX;

/// Maximum length of a single RESP2 status, error, integer, or bulk-header line
/// (excluding the leading type byte and trailing CRLF).
pub const LINE_MAX: usize = 4096;

/// Maximum bulk payload accepted for `INFO` replies, which on Redis and Valkey
/// can exceed `VAL_MAX` (8 KiB). Still strictly bounded at 4 MiB.
pub const INFO_BULK_MAX: usize = 4 * 1024 * 1024;

/// Fixed read buffer size per connection (matches `emberkv-client`).
const READ_BUF_SIZE: usize = 64 * 1024;

/// Maximum bytes tried in one nonblocking write before handing the remainder to
/// a scoped writer thread. Sized at 2 MiB (same in `emberkv-client`) so
/// pipelined batches up to depth 1024 with values up to 1 KiB (~1.35 MiB
/// worst-case with 255-byte keys and `PX` TTL) stay on the same single
/// nonblocking write path in both protocols, falling back to the scoped writer
/// only if the kernel socket buffer fills or the batch exceeds this bound.
const DIRECT_WRITE_MAX: usize = 2 * 1024 * 1024;

/// One parsed RESP2 reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RespReply {
    /// Simple string (`+<text>\r\n`). Uses `Cow::Borrowed("OK")` for `+OK`
    /// so `SET` replies do not allocate.
    Simple(Cow<'static, str>),
    /// Error reply (`-<text>\r\n`).
    Error(String),
    /// Signed 64-bit integer (`:<n>\r\n`).
    Integer(i64),
    /// Bulk string (`$<len>\r\n<bytes>\r\n`).
    Bulk(Vec<u8>),
    /// Null bulk string (`$-1\r\n`).
    NullBulk,
}

/// Outcome of attempting to parse one RESP2 reply from the front of a slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseStatus {
    /// One complete reply was decoded, consuming `consumed` bytes.
    Complete { reply: RespReply, consumed: usize },
    /// More bytes are needed before a complete reply or error can be decided.
    NeedMore,
    /// The input violates RESP2 syntax or exceeds the configured size bound.
    Invalid(String),
}

/// Formats `n` in ASCII decimal into the tail of `buf` without allocating.
fn fmt_u64(mut n: u64, buf: &mut [u8; 20]) -> &[u8] {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    &buf[i..]
}

fn push_bulk(dst: &mut Vec<u8>, data: &[u8]) {
    dst.push(b'$');
    let mut num = [0u8; 20];
    dst.extend_from_slice(fmt_u64(data.len() as u64, &mut num));
    dst.extend_from_slice(b"\r\n");
    dst.extend_from_slice(data);
    dst.extend_from_slice(b"\r\n");
}

/// Appends a RESP2 `GET <key>` command to `dst`.
pub fn encode_get(key: &[u8], dst: &mut Vec<u8>) {
    dst.extend_from_slice(b"*2\r\n$3\r\nGET\r\n");
    push_bulk(dst, key);
}

/// Appends a RESP2 `SET <key> <value>` or `SET <key> <value> PX <ms>` command
/// to `dst`.
pub fn encode_set(key: &[u8], value: &[u8], ttl_ms: Option<u64>, dst: &mut Vec<u8>) {
    match ttl_ms {
        None => {
            dst.extend_from_slice(b"*3\r\n$3\r\nSET\r\n");
            push_bulk(dst, key);
            push_bulk(dst, value);
        }
        Some(ms) => {
            dst.extend_from_slice(b"*5\r\n$3\r\nSET\r\n");
            push_bulk(dst, key);
            push_bulk(dst, value);
            dst.extend_from_slice(b"$2\r\nPX\r\n");
            let mut num = [0u8; 20];
            push_bulk(dst, fmt_u64(ms, &mut num));
        }
    }
}

/// Appends a RESP2 `INFO` command to `dst`.
pub fn encode_info(dst: &mut Vec<u8>) {
    dst.extend_from_slice(b"*1\r\n$4\r\nINFO\r\n");
}

/// Appends a RESP2 `DBSIZE` command to `dst`.
pub fn encode_dbsize(dst: &mut Vec<u8>) {
    dst.extend_from_slice(b"*1\r\n$6\r\nDBSIZE\r\n");
}

fn parse_resp_i64(line: &[u8]) -> Option<i64> {
    if line.is_empty() {
        return None;
    }
    let digits = if matches!(line[0], b'+' | b'-') {
        &line[1..]
    } else {
        line
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(line).ok()?.parse::<i64>().ok()
}

/// Parses one RESP2 reply from the start of `buf`, rejecting bulk payloads
/// larger than `VAL_MAX` and header/status lines longer than `LINE_MAX`.
pub fn parse_reply(buf: &[u8]) -> ParseStatus {
    parse_reply_with_limit(buf, VAL_MAX)
}

/// Parses one RESP2 reply from the start of `buf`, rejecting bulk payloads
/// larger than `max_bulk` and header/status lines longer than `LINE_MAX`.
pub fn parse_reply_with_limit(buf: &[u8], max_bulk: usize) -> ParseStatus {
    let Some(&prefix) = buf.first() else {
        return ParseStatus::NeedMore;
    };
    if !matches!(prefix, b'+' | b'-' | b':' | b'$') {
        return ParseStatus::Invalid(format!("unexpected RESP2 reply prefix 0x{prefix:02x}"));
    }

    let mut crlf_pos = None;
    let body = &buf[1..];
    for (idx, &b) in body.iter().enumerate() {
        if idx > LINE_MAX {
            return ParseStatus::Invalid(format!("RESP2 line exceeds {LINE_MAX} bytes"));
        }
        if b == b'\n' {
            return ParseStatus::Invalid("bare LF in RESP2 line".into());
        }
        if b == b'\r' {
            match body.get(idx + 1) {
                None => return ParseStatus::NeedMore,
                Some(&b'\n') => {
                    crlf_pos = Some(idx);
                    break;
                }
                Some(_) => return ParseStatus::Invalid("bare CR in RESP2 line".into()),
            }
        }
    }
    let Some(rel_crlf) = crlf_pos else {
        if body.len() > LINE_MAX {
            return ParseStatus::Invalid(format!("RESP2 line exceeds {LINE_MAX} bytes"));
        }
        return ParseStatus::NeedMore;
    };

    let line = &body[..rel_crlf];
    let line_end = 1 + rel_crlf + 2;

    match prefix {
        b'+' => {
            if line == b"OK" {
                ParseStatus::Complete {
                    reply: RespReply::Simple(Cow::Borrowed("OK")),
                    consumed: line_end,
                }
            } else if line.is_empty() {
                ParseStatus::Complete {
                    reply: RespReply::Simple(Cow::Borrowed("")),
                    consumed: line_end,
                }
            } else {
                match std::str::from_utf8(line) {
                    Ok(s) => ParseStatus::Complete {
                        reply: RespReply::Simple(Cow::Owned(s.to_owned())),
                        consumed: line_end,
                    },
                    Err(_) => ParseStatus::Invalid("simple string is not valid UTF-8".into()),
                }
            }
        }
        b'-' => match std::str::from_utf8(line) {
            Ok(s) => ParseStatus::Complete {
                reply: RespReply::Error(s.to_owned()),
                consumed: line_end,
            },
            Err(_) => ParseStatus::Invalid("error reply is not valid UTF-8".into()),
        },
        b':' => match parse_resp_i64(line) {
            Some(n) => ParseStatus::Complete {
                reply: RespReply::Integer(n),
                consumed: line_end,
            },
            None => ParseStatus::Invalid("malformed RESP2 integer".into()),
        },
        b'$' => {
            if line == b"-1" {
                return ParseStatus::Complete {
                    reply: RespReply::NullBulk,
                    consumed: line_end,
                };
            }
            if line.is_empty() || !line.iter().all(u8::is_ascii_digit) {
                return ParseStatus::Invalid("malformed RESP2 bulk length".into());
            }
            let Some(n) = std::str::from_utf8(line)
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
            else {
                return ParseStatus::Invalid("RESP2 bulk length overflow".into());
            };
            if n > max_bulk {
                return ParseStatus::Invalid(format!(
                    "RESP2 bulk length {n} exceeds maximum {max_bulk}"
                ));
            }
            let Some(body_end) = line_end.checked_add(n) else {
                return ParseStatus::Invalid("RESP2 bulk length overflow".into());
            };
            let Some(total) = body_end.checked_add(2) else {
                return ParseStatus::Invalid("RESP2 bulk length overflow".into());
            };
            if buf.len() < total {
                if buf.len() > body_end && buf[body_end] != b'\r' {
                    return ParseStatus::Invalid("bulk string missing trailing CRLF".into());
                }
                return ParseStatus::NeedMore;
            }
            if buf[body_end] != b'\r' || buf[body_end + 1] != b'\n' {
                return ParseStatus::Invalid("bulk string missing trailing CRLF".into());
            }
            ParseStatus::Complete {
                reply: RespReply::Bulk(buf[line_end..body_end].to_vec()),
                consumed: total,
            }
        }
        _ => unreachable!(),
    }
}

fn read_reply_from(
    mut stream: &TcpStream,
    rbuf: &mut Vec<u8>,
    rpos: &mut usize,
    rlen: &mut usize,
    max_bulk: usize,
) -> io::Result<RespReply> {
    // Largest valid reply: 1 (prefix) + LINE_MAX + 2 (CRLF) + max_bulk + 2 (CRLF).
    let max_frame = 1 + LINE_MAX + 2 + max_bulk + 2;
    loop {
        match parse_reply_with_limit(&rbuf[*rpos..*rlen], max_bulk) {
            ParseStatus::Complete { reply, consumed } => {
                *rpos += consumed;
                if *rpos == *rlen {
                    *rpos = 0;
                    *rlen = 0;
                }
                return Ok(reply);
            }
            ParseStatus::Invalid(msg) => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
            }
            ParseStatus::NeedMore => {}
        }
        if rbuf.is_empty() {
            rbuf.resize(READ_BUF_SIZE, 0);
        }
        if *rpos > 0 {
            let unread = *rlen - *rpos;
            rbuf.copy_within(*rpos..*rlen, 0);
            *rpos = 0;
            *rlen = unread;
        }
        if *rlen >= max_frame {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "RESP2 reply exceeds bounded read buffer",
            ));
        }
        if *rlen == rbuf.len() {
            let new_len = rbuf.len().saturating_mul(2).min(max_frame);
            rbuf.resize(new_len, 0);
        }
        let end = (*rlen + READ_BUF_SIZE).min(rbuf.len());
        let n = loop {
            match stream.read(&mut rbuf[*rlen..end]) {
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
        *rlen += n;
    }
}

/// Closes the socket if a panic unwinds while a pipeline writer thread is active.
struct ShutdownGuard<'a> {
    stream: &'a TcpStream,
    armed: bool,
}

impl Drop for ShutdownGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.stream.shutdown(Shutdown::Both);
        }
    }
}

/// A blocking RESP2 connection to a single host and port.
///
/// After any I/O or protocol framing error, the stream position can no longer
/// be trusted and the connection is poisoned for all subsequent calls.
pub struct RespClient {
    stream: TcpStream,
    /// Fixed-length read buffer (initialized once to `READ_BUF_SIZE` on first
    /// read, grown up to `max_frame` only for large `INFO` replies); unread
    /// bytes occupy `rbuf[rpos..rlen]`.
    rbuf: Vec<u8>,
    rpos: usize,
    rlen: usize,
    wbuf: Vec<u8>,
    /// True after at least one request/batch has completed on this connection,
    /// enabling the idle-socket unsolicited-bytes check before the next send
    /// (matches `emberkv-client`).
    idle_after_request: bool,
    broken: bool,
}

impl RespClient {
    /// Connects to `host:port` with `TCP_NODELAY` and the same blocking socket
    /// timeout settings as `emberkv-client` (no timeout).
    pub fn connect(host: &str, port: u16) -> io::Result<RespClient> {
        Self::from_stream(TcpStream::connect((host, port))?)
    }

    /// Wraps an already connected TCP stream with `TCP_NODELAY`.
    pub fn from_stream(stream: TcpStream) -> io::Result<RespClient> {
        stream.set_nodelay(true)?;
        Ok(RespClient {
            stream,
            rbuf: Vec::new(),
            rpos: 0,
            rlen: 0,
            wbuf: Vec::new(),
            idle_after_request: false,
            broken: false,
        })
    }

    fn break_connection(&mut self) {
        if !self.broken {
            self.broken = true;
            let _ = self.stream.shutdown(Shutdown::Both);
        }
    }

    /// Rejects any unsolicited bytes already buffered in `rbuf` or waiting in
    /// the socket receive buffer before a new request or batch is sent,
    /// matching `emberkv-client`'s idle-socket check.
    fn ensure_idle(&mut self) -> io::Result<()> {
        if self.rpos < self.rlen {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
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
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsolicited bytes received while connection was idle",
            )),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => restore,
            Err(e) => Err(e),
        }
    }

    /// Rejects any buffered surplus bytes left after the last expected reply
    /// of an exchange and enables idle peeking for subsequent sends.
    fn finish_exchange(&mut self) -> io::Result<()> {
        if self.rpos < self.rlen {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsolicited trailing bytes left after response",
            ));
        }
        self.idle_after_request = true;
        Ok(())
    }

    fn send_wbuf_and_read(&mut self, max_bulk: usize) -> io::Result<RespReply> {
        if self.broken {
            self.wbuf.clear();
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection failed earlier and must not be reused",
            ));
        }
        let res = (|| {
            self.ensure_idle()?;
            self.stream.write_all(&self.wbuf)?;
            let reply = read_reply_from(
                &self.stream,
                &mut self.rbuf,
                &mut self.rpos,
                &mut self.rlen,
                max_bulk,
            )?;
            self.finish_exchange()?;
            Ok(reply)
        })();
        self.wbuf.clear();
        if res.is_err() {
            self.break_connection();
        }
        res
    }

    /// Executes `GET <key>`.
    ///
    /// Returns `Ok(Ok(Some(val)))` on a bulk hit, `Ok(Ok(None))` on a null bulk
    /// miss, `Ok(Err(msg))` on a RESP error reply (`-ERR`, `-OOM`, `-LOADING`,
    /// etc.), and `Err(io::Error)` on transport or framing errors.
    pub fn get(&mut self, key: &[u8]) -> io::Result<Result<Option<Vec<u8>>, String>> {
        self.wbuf.clear();
        encode_get(key, &mut self.wbuf);
        match self.send_wbuf_and_read(VAL_MAX)? {
            RespReply::Bulk(v) => Ok(Ok(Some(v))),
            RespReply::NullBulk => Ok(Ok(None)),
            RespReply::Error(e) => Ok(Err(e)),
            other => {
                self.break_connection();
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected reply to GET: {other:?}"),
                ))
            }
        }
    }

    /// Executes `SET <key> <value>` (when `ttl_ms` is `None`) or
    /// `SET <key> <value> PX <ms>` (when `ttl_ms` is `Some(ms)`).
    pub fn set(
        &mut self,
        key: &[u8],
        value: &[u8],
        ttl_ms: Option<u64>,
    ) -> io::Result<Result<(), String>> {
        self.wbuf.clear();
        encode_set(key, value, ttl_ms, &mut self.wbuf);
        match self.send_wbuf_and_read(VAL_MAX)? {
            RespReply::Simple(s) if s.as_ref() == "OK" => Ok(Ok(())),
            RespReply::Error(e) => Ok(Err(e)),
            other => {
                self.break_connection();
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected reply to SET: {other:?}"),
                ))
            }
        }
    }

    /// Executes `INFO` and returns the bulk payload as UTF-8 text.
    pub fn info(&mut self) -> io::Result<Result<String, String>> {
        self.wbuf.clear();
        encode_info(&mut self.wbuf);
        match self.send_wbuf_and_read(INFO_BULK_MAX)? {
            RespReply::Bulk(b) => match String::from_utf8(b) {
                Ok(s) => Ok(Ok(s)),
                Err(_) => {
                    self.break_connection();
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "INFO reply is not valid UTF-8",
                    ))
                }
            },
            RespReply::Error(e) => Ok(Err(e)),
            other => {
                self.break_connection();
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected reply to INFO: {other:?}"),
                ))
            }
        }
    }

    /// Executes `DBSIZE` and returns the integer key count.
    pub fn dbsize(&mut self) -> io::Result<Result<i64, String>> {
        self.wbuf.clear();
        encode_dbsize(&mut self.wbuf);
        match self.send_wbuf_and_read(VAL_MAX)? {
            RespReply::Integer(n) => Ok(Ok(n)),
            RespReply::Error(e) => Ok(Err(e)),
            other => {
                self.break_connection();
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected reply to DBSIZE: {other:?}"),
                ))
            }
        }
    }

    /// Starts a pipelined batch reusing this client's write buffer.
    pub fn pipeline(&mut self) -> RespPipeline<'_> {
        self.wbuf.clear();
        RespPipeline {
            client: self,
            count: 0,
        }
    }

    fn finish_pipeline(
        &mut self,
        count: usize,
        mut on_reply: impl FnMut(usize),
    ) -> io::Result<Vec<RespReply>> {
        if count == 0 {
            self.wbuf.clear();
            return Ok(Vec::new());
        }
        if self.broken {
            self.wbuf.clear();
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection failed earlier and must not be reused",
            ));
        }
        if let Err(e) = self.ensure_idle() {
            self.wbuf.clear();
            self.break_connection();
            return Err(e);
        }

        let mut out = std::mem::take(&mut self.wbuf);
        let result = thread::scope(|scope| {
            let prefix = &out[..out.len().min(DIRECT_WRITE_MAX)];
            let start_res: io::Result<Option<_>> = (|| {
                self.stream.set_nonblocking(true)?;
                let written = loop {
                    match self.stream.write(prefix) {
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break Ok(0),
                        other => break other,
                    }
                };
                let restore = self.stream.set_nonblocking(false);
                let written = written?;
                restore?;
                let remaining = &out[written..];
                if remaining.is_empty() {
                    Ok(None)
                } else {
                    let mut wstream = self.stream.try_clone()?;
                    let handle = thread::Builder::new().spawn_scoped(scope, move || {
                        let r = wstream.write_all(remaining);
                        if r.is_err() {
                            let _ = wstream.shutdown(Shutdown::Both);
                        }
                        r
                    })?;
                    Ok(Some(handle))
                }
            })();
            let mut writer = match start_res {
                Ok(w) => w,
                Err(e) => {
                    self.break_connection();
                    return Err(e);
                }
            };

            let mut replies = Vec::with_capacity(count);
            let read_res = {
                let mut guard = ShutdownGuard {
                    stream: &self.stream,
                    armed: writer.is_some(),
                };
                let mut res = Ok(());
                for i in 0..count {
                    match read_reply_from(
                        &self.stream,
                        &mut self.rbuf,
                        &mut self.rpos,
                        &mut self.rlen,
                        VAL_MAX,
                    ) {
                        Ok(reply) => {
                            replies.push(reply);
                            on_reply(i);
                        }
                        Err(e) => {
                            res = Err(e);
                            break;
                        }
                    }
                }
                if res.is_ok() {
                    if self.rpos < self.rlen {
                        res = Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unsolicited trailing bytes left after response",
                        ));
                    } else {
                        self.idle_after_request = true;
                        guard.armed = false;
                    }
                }
                res
            };
            if read_res.is_err() {
                self.break_connection();
            }
            let write_res = match writer.take() {
                Some(h) => h
                    .join()
                    .map_err(|_| io::Error::other("RESP pipeline writer thread panicked"))?,
                None => Ok(()),
            };
            if write_res.is_err() {
                self.break_connection();
            }
            read_res?;
            write_res?;
            Ok(replies)
        });

        out.clear();
        self.wbuf = out;
        result
    }
}

/// A pipelined batch of RESP2 commands sent over one [`RespClient`].
pub struct RespPipeline<'a> {
    client: &'a mut RespClient,
    count: usize,
}

impl RespPipeline<'_> {
    /// Queues `GET <key>`; returns its 0-based position in the batch.
    pub fn get(&mut self, key: &[u8]) -> usize {
        let pos = self.count;
        encode_get(key, &mut self.client.wbuf);
        self.count += 1;
        pos
    }

    /// Queues `SET <key> <value>` or `SET <key> <value> PX <ms>`; returns its
    /// 0-based position in the batch.
    pub fn set(&mut self, key: &[u8], value: &[u8], ttl_ms: Option<u64>) -> usize {
        let pos = self.count;
        encode_set(key, value, ttl_ms, &mut self.client.wbuf);
        self.count += 1;
        pos
    }

    /// Queues `DBSIZE`; returns its 0-based position in the batch.
    pub fn dbsize(&mut self) -> usize {
        let pos = self.count;
        encode_dbsize(&mut self.client.wbuf);
        self.count += 1;
        pos
    }

    /// Sends the queued commands and reads every reply in send order.
    pub fn finish(self) -> io::Result<Vec<RespReply>> {
        self.finish_with(|_| {})
    }

    /// Sends the queued commands and reads every reply in send order, calling
    /// `on_reply(pos)` as soon as reply `pos` has been read.
    pub fn finish_with(mut self, on_reply: impl FnMut(usize)) -> io::Result<Vec<RespReply>> {
        let count = self.count;
        self.count = 0;
        self.client.finish_pipeline(count, on_reply)
    }
}

impl Drop for RespPipeline<'_> {
    fn drop(&mut self) {
        if self.count > 0 {
            self.client.wbuf.clear();
            self.count = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn encodes_all_supported_commands() {
        let mut buf = Vec::new();
        encode_get(b"k01", &mut buf);
        assert_eq!(buf, b"*2\r\n$3\r\nGET\r\n$3\r\nk01\r\n");

        buf.clear();
        encode_set(b"k01", b"val", None, &mut buf);
        assert_eq!(buf, b"*3\r\n$3\r\nSET\r\n$3\r\nk01\r\n$3\r\nval\r\n");

        buf.clear();
        encode_set(b"k01", b"a\r\nb\0", Some(1500), &mut buf);
        assert_eq!(
            buf,
            b"*5\r\n$3\r\nSET\r\n$3\r\nk01\r\n$5\r\na\r\nb\0\r\n$2\r\nPX\r\n$4\r\n1500\r\n"
        );

        buf.clear();
        encode_set(b"k", b"", None, &mut buf);
        assert_eq!(buf, b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$0\r\n\r\n");

        buf.clear();
        encode_info(&mut buf);
        assert_eq!(buf, b"*1\r\n$4\r\nINFO\r\n");

        buf.clear();
        encode_dbsize(&mut buf);
        assert_eq!(buf, b"*1\r\n$6\r\nDBSIZE\r\n");
    }

    #[test]
    fn parses_every_reply_type_and_back_to_back_stream() {
        let mut max_bulk_wire = format!("${VAL_MAX}\r\n").into_bytes();
        let max_payload = vec![0xABu8; VAL_MAX];
        max_bulk_wire.extend_from_slice(&max_payload);
        max_bulk_wire.extend_from_slice(b"\r\n");

        let cases = [
            (b"+OK\r\n".to_vec(), RespReply::Simple("OK".into())),
            (b"+\r\n".to_vec(), RespReply::Simple(Cow::Borrowed(""))),
            (
                b"-ERR syntax error\r\n".to_vec(),
                RespReply::Error("ERR syntax error".into()),
            ),
            (
                b"-OOM command not allowed\r\n".to_vec(),
                RespReply::Error("OOM command not allowed".into()),
            ),
            (
                b"-LOADING dataset\r\n".to_vec(),
                RespReply::Error("LOADING dataset".into()),
            ),
            (b":0\r\n".to_vec(), RespReply::Integer(0)),
            (b":42\r\n".to_vec(), RespReply::Integer(42)),
            (b":-1\r\n".to_vec(), RespReply::Integer(-1)),
            (
                b":-9223372036854775808\r\n".to_vec(),
                RespReply::Integer(i64::MIN),
            ),
            (
                b":9223372036854775807\r\n".to_vec(),
                RespReply::Integer(i64::MAX),
            ),
            (b"$0\r\n\r\n".to_vec(), RespReply::Bulk(Vec::new())),
            (
                b"$6\r\na\r\nb\0\xff\r\n".to_vec(),
                RespReply::Bulk(b"a\r\nb\0\xff".to_vec()),
            ),
            (max_bulk_wire, RespReply::Bulk(max_payload)),
            (b"$-1\r\n".to_vec(), RespReply::NullBulk),
        ];

        // Single-reply checks and combined stream check.
        let mut combined = Vec::new();
        for (wire, expected) in &cases {
            assert_eq!(
                parse_reply(wire),
                ParseStatus::Complete {
                    reply: expected.clone(),
                    consumed: wire.len(),
                }
            );
            combined.extend_from_slice(wire);
        }

        let mut offset = 0;
        for (_, expected) in &cases {
            match parse_reply(&combined[offset..]) {
                ParseStatus::Complete { reply, consumed } => {
                    assert_eq!(&reply, expected);
                    offset += consumed;
                }
                other => panic!("expected Complete at offset {offset}, got {other:?}"),
            }
        }
        assert_eq!(offset, combined.len());
        assert_eq!(parse_reply(&combined[offset..]), ParseStatus::NeedMore);
    }

    #[test]
    fn parses_incrementally_at_every_byte_boundary() {
        let cases: [(&[u8], RespReply); 6] = [
            (b"+OK\r\n", RespReply::Simple("OK".into())),
            (b"-ERR boom\r\n", RespReply::Error("ERR boom".into())),
            (b":-12345\r\n", RespReply::Integer(-12345)),
            (b"$0\r\n\r\n", RespReply::Bulk(Vec::new())),
            (
                b"$7\r\nhe\r\nlo\0\r\n",
                RespReply::Bulk(b"he\r\nlo\0".to_vec()),
            ),
            (b"$-1\r\n", RespReply::NullBulk),
        ];

        for (wire, expected) in cases {
            for split in 0..wire.len() {
                assert_eq!(
                    parse_reply(&wire[..split]),
                    ParseStatus::NeedMore,
                    "split={split} on {wire:?}"
                );
            }
            assert_eq!(
                parse_reply(wire),
                ParseStatus::Complete {
                    reply: expected,
                    consumed: wire.len(),
                }
            );
        }
    }

    #[test]
    fn rejects_oversized_bulk_and_overlong_lines() {
        let over_bulk = format!("${}\r\n", VAL_MAX + 1);
        assert!(matches!(
            parse_reply(over_bulk.as_bytes()),
            ParseStatus::Invalid(_)
        ));
        assert!(matches!(
            parse_reply(b"$999999999999\r\n"),
            ParseStatus::Invalid(_)
        ));
        assert!(matches!(
            parse_reply(b"$9223372036854775808\r\n"),
            ParseStatus::Invalid(_)
        ));

        // Exact LINE_MAX succeeds; LINE_MAX + 1 fails both with and without CRLF.
        let mut exact_line = vec![b'+'];
        exact_line.extend(std::iter::repeat_n(b'a', LINE_MAX));
        exact_line.extend_from_slice(b"\r\n");
        assert!(matches!(
            parse_reply(&exact_line),
            ParseStatus::Complete { .. }
        ));

        let mut over_line_no_crlf = vec![b'+'];
        over_line_no_crlf.extend(std::iter::repeat_n(b'a', LINE_MAX + 1));
        assert!(matches!(
            parse_reply(&over_line_no_crlf),
            ParseStatus::Invalid(_)
        ));

        let mut over_line_with_crlf = over_line_no_crlf;
        over_line_with_crlf.extend_from_slice(b"\r\n");
        assert!(matches!(
            parse_reply(&over_line_with_crlf),
            ParseStatus::Invalid(_)
        ));
    }

    #[test]
    fn rejects_malformed_lines_without_panicking() {
        let bad_inputs: &[&[u8]] = &[
            b"*1\r\n$2\r\nOK\r\n",
            b"OK\r\n",
            b"\r\n",
            b"\n",
            b"\0",
            b"+OK\n",
            b"-ERR\n",
            b":1\n",
            b"$-1\n",
            b"+OK\rX\r\n",
            b":1\r2\r\n",
            b":\r\n",
            b":abc\r\n",
            b":+\r\n",
            b": 1\r\n",
            b":1 \r\n",
            b":-\r\n",
            b":99999999999999999999999\r\n",
            b"$\r\n",
            b"$abc\r\n",
            b"$-0\r\n",
            b"$-0\r\n\r\n",
            b"$-2\r\n",
            b"$+3\r\n",
            b"$ 3\r\n",
            b"$3\r\nabcXX",
            b"$3\r\nabc\rX",
            b"$3\r\nabc\n\r",
            b"$0\r\nXX",
            b"+\xff\r\n",
            b"-\xff\r\n",
        ];

        for &input in bad_inputs {
            assert!(
                matches!(parse_reply(input), ParseStatus::Invalid(_)),
                "expected Invalid for {input:?}"
            );
        }
    }

    #[test]
    fn client_handles_dribbled_bytes_errors_info_dbsize_and_poisoning() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            let mut sink = [0u8; 4096];
            // 1. SET -> +OK\r\n dribbled 1 byte at a time
            let _ = s.read(&mut sink).expect("read set");
            for &b in b"+OK\r\n" {
                s.write_all(&[b]).expect("write");
            }
            // 2. GET -> bulk hit
            let _ = s.read(&mut sink).expect("read get hit");
            s.write_all(b"$3\r\nval\r\n").expect("write");
            // 3. GET -> null bulk miss
            let _ = s.read(&mut sink).expect("read get miss");
            s.write_all(b"$-1\r\n").expect("write");
            // 4. GET -> -OOM error
            let _ = s.read(&mut sink).expect("read get err");
            s.write_all(b"-OOM full\r\n").expect("write");
            // 5. DBSIZE -> :7\r\n
            let _ = s.read(&mut sink).expect("read dbsize");
            s.write_all(b":7\r\n").expect("write");
            // 6. INFO -> bulk larger than VAL_MAX (within INFO_BULK_MAX)
            let _ = s.read(&mut sink).expect("read info");
            let big_info = "x".repeat(VAL_MAX + 512);
            let header = format!("${}\r\n", big_info.len());
            s.write_all(header.as_bytes()).expect("write");
            s.write_all(big_info.as_bytes()).expect("write");
            s.write_all(b"\r\n").expect("write");
            // 7. GET -> oversized bulk poisons the connection
            let _ = s.read(&mut sink).expect("read oversized");
            let bad = format!("${}\r\n", VAL_MAX + 1);
            let _ = s.write_all(bad.as_bytes());
        });

        let mut client = RespClient::connect("127.0.0.1", port).expect("connect");
        assert_eq!(client.set(b"k", b"val", None).expect("io"), Ok(()));
        assert_eq!(client.get(b"k").expect("io"), Ok(Some(b"val".to_vec())));
        assert_eq!(client.get(b"miss").expect("io"), Ok(None));
        assert_eq!(client.get(b"err").expect("io"), Err("OOM full".to_string()));
        assert_eq!(client.dbsize().expect("io"), Ok(7));
        let info = client.info().expect("io").expect("info ok");
        assert_eq!(info.len(), VAL_MAX + 512);

        let err = client.get(b"huge").expect_err("oversized must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let poisoned = client
            .get(b"after")
            .expect_err("connection must stay poisoned");
        assert_eq!(poisoned.kind(), io::ErrorKind::BrokenPipe);

        server.join().expect("server");
    }

    #[test]
    fn pipeline_sends_small_and_large_batches_and_reports_reply_order() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let big_count = 300usize;
        let big_val = vec![b'z'; 8192];
        let expected_big_bytes = {
            let mut tmp = Vec::new();
            for _ in 0..big_count {
                encode_set(b"bigk", &big_val, None, &mut tmp);
            }
            tmp.len()
        };
        assert!(expected_big_bytes > DIRECT_WRITE_MAX);

        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            // 1. Small batch of 3 commands: SET, GET, DBSIZE.
            let mut expected_small = Vec::new();
            encode_set(b"k1", b"v1", Some(2000), &mut expected_small);
            encode_get(b"k1", &mut expected_small);
            encode_dbsize(&mut expected_small);
            let mut got_small = vec![0u8; expected_small.len()];
            s.read_exact(&mut got_small).expect("read small batch");
            assert_eq!(got_small, expected_small);
            s.write_all(b"+OK\r\n$2\r\nv1\r\n:1\r\n")
                .expect("write small replies");

            // 2. Large batch (> DIRECT_WRITE_MAX) exercises scoped writer.
            let mut remaining = expected_big_bytes;
            let mut chunk = [0u8; 8192];
            while remaining > 0 {
                let want = remaining.min(chunk.len());
                let n = s.read(&mut chunk[..want]).expect("read big batch");
                assert!(n > 0);
                remaining -= n;
            }
            let replies = "+OK\r\n".repeat(big_count);
            s.write_all(replies.as_bytes()).expect("write big replies");
        });

        let mut client = RespClient::connect("127.0.0.1", port).expect("connect");
        // Empty pipeline sends nothing.
        assert_eq!(client.pipeline().finish().expect("empty"), Vec::new());

        // Small batch with callback order check.
        let mut seen = Vec::new();
        let mut pipe = client.pipeline();
        assert_eq!(pipe.set(b"k1", b"v1", Some(2000)), 0);
        assert_eq!(pipe.get(b"k1"), 1);
        assert_eq!(pipe.dbsize(), 2);
        let replies = pipe.finish_with(|i| seen.push(i)).expect("small pipeline");
        assert_eq!(seen, vec![0, 1, 2]);
        assert_eq!(
            replies,
            vec![
                RespReply::Simple("OK".into()),
                RespReply::Bulk(b"v1".to_vec()),
                RespReply::Integer(1),
            ]
        );

        // Large batch (> DIRECT_WRITE_MAX).
        let mut pipe = client.pipeline();
        for _ in 0..big_count {
            pipe.set(b"bigk", &big_val, None);
        }
        let replies = pipe.finish().expect("big pipeline");
        assert_eq!(replies.len(), big_count);
        assert!(replies.iter().all(|r| *r == RespReply::Simple("OK".into())));

        server.join().expect("server");
    }

    fn resp_pair() -> (RespClient, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        let stream = TcpStream::connect(l.local_addr().expect("addr")).expect("connect");
        let (peer, _) = l.accept().expect("accept");
        let client = RespClient::from_stream(stream).expect("from_stream");
        (client, peer)
    }

    #[test]
    fn surplus_bytes_after_set_and_pipeline_error_and_poison() {
        // Case 1: "+OK\r\n+OK\r\n" coalesced after one SET errors and poisons.
        let (mut client, mut peer) = resp_pair();
        peer.write_all(b"+OK\r\n+OK\r\n").expect("write surplus");
        let err = client
            .set(b"k", b"v", None)
            .expect_err("surplus bytes after SET must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let poisoned = client
            .set(b"k2", b"v2", None)
            .expect_err("connection must stay poisoned");
        assert_eq!(poisoned.kind(), io::ErrorKind::BrokenPipe);

        // Case 2: surplus reply left after a pipeline errors and poisons.
        let (mut client, mut peer) = resp_pair();
        peer.write_all(b"+OK\r\n+OK\r\n+OK\r\n")
            .expect("write pipeline surplus");
        let mut pipe = client.pipeline();
        pipe.set(b"k1", b"v1", None);
        pipe.set(b"k2", b"v2", None);
        let err = pipe
            .finish()
            .expect_err("surplus bytes after pipeline must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            client
                .get(b"k1")
                .expect_err("connection must stay poisoned")
                .kind(),
            io::ErrorKind::BrokenPipe
        );

        // Case 3: unsolicited bytes arriving on an idle socket between two SETs
        // are caught by ensure_idle before sending the second SET.
        let (mut client, mut peer) = resp_pair();
        peer.write_all(b"+OK\r\n").expect("write first ok");
        assert_eq!(client.set(b"k1", b"v1", None).expect("io"), Ok(()));
        peer.write_all(b"+OK\r\n").expect("write unsolicited");
        let err = client
            .set(b"k2", b"v2", None)
            .expect_err("unsolicited idle bytes must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            client
                .set(b"k3", b"v3", None)
                .expect_err("connection must stay poisoned")
                .kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn parse_ok_uses_borrowed_str_without_allocating() {
        assert!(matches!(
            parse_reply(b"+OK\r\n"),
            ParseStatus::Complete {
                reply: RespReply::Simple(Cow::Borrowed("OK")),
                consumed: 5,
            }
        ));
    }

    #[test]
    fn pipeline_reads_coalesced_and_split_replies_across_reads() {
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let mut expected_req = Vec::new();
        encode_set(b"k1", b"hello", None, &mut expected_req);
        encode_get(b"k1", &mut expected_req);
        encode_set(b"k2", b"world!", None, &mut expected_req);
        encode_get(b"k2", &mut expected_req);
        let mut followup_req = Vec::new();
        encode_get(b"k3", &mut followup_req);

        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            let mut got = vec![0u8; expected_req.len()];
            s.read_exact(&mut got).expect("read pipeline");
            assert_eq!(got, expected_req);

            // Coalesce reply 0 with half of reply 1, then split replies 1..3
            // across separate writes to exercise rpos/rlen compaction.
            s.write_all(b"+OK\r\n$5\r\nhe").expect("write chunk 1");
            thread::sleep(Duration::from_millis(10));
            s.write_all(b"llo\r\n+O").expect("write chunk 2");
            thread::sleep(Duration::from_millis(10));
            s.write_all(b"K\r\n$6\r\nwo").expect("write chunk 3");
            thread::sleep(Duration::from_millis(10));
            s.write_all(b"rld!\r\n").expect("write chunk 4");

            let mut next = vec![0u8; followup_req.len()];
            s.read_exact(&mut next).expect("read followup");
            assert_eq!(next, followup_req);
            s.write_all(b"$4\r\ndone\r\n").expect("write followup");
        });

        let mut client = RespClient::connect("127.0.0.1", port).expect("connect");
        let mut pipe = client.pipeline();
        pipe.set(b"k1", b"hello", None);
        pipe.get(b"k1");
        pipe.set(b"k2", b"world!", None);
        pipe.get(b"k2");
        let replies = pipe.finish().expect("split replies");
        assert_eq!(
            replies,
            vec![
                RespReply::Simple(Cow::Borrowed("OK")),
                RespReply::Bulk(b"hello".to_vec()),
                RespReply::Simple(Cow::Borrowed("OK")),
                RespReply::Bulk(b"world!".to_vec()),
            ]
        );
        assert_eq!(client.rpos, 0);
        assert_eq!(client.rlen, 0);
        assert_eq!(
            client.get(b"k3").expect("followup"),
            Ok(Some(b"done".to_vec()))
        );
        server.join().expect("server");
    }

    #[test]
    fn accepts_plus_signed_integers_rejects_negative_zero_bulk_and_allows_4mib_info() {
        assert_eq!(
            parse_reply(b":+5\r\n"),
            ParseStatus::Complete {
                reply: RespReply::Integer(5),
                consumed: 5,
            }
        );
        assert_eq!(
            parse_reply(b":+0\r\n"),
            ParseStatus::Complete {
                reply: RespReply::Integer(0),
                consumed: 5,
            }
        );
        assert!(matches!(parse_reply(b":+\r\n"), ParseStatus::Invalid(_)));
        assert!(matches!(parse_reply(b"$-0\r\n"), ParseStatus::Invalid(_)));
        assert!(matches!(
            parse_reply(b"$-0\r\n\r\n"),
            ParseStatus::Invalid(_)
        ));

        assert_eq!(INFO_BULK_MAX, 4 * 1024 * 1024);
        let over_info = format!("${}\r\n", INFO_BULK_MAX + 1);
        assert!(matches!(
            parse_reply_with_limit(over_info.as_bytes(), INFO_BULK_MAX),
            ParseStatus::Invalid(_)
        ));

        // End-to-end INFO larger than the old 256 KiB cap (and larger than the
        // 64 KiB initial read buffer) succeeds within the 4 MiB limit.
        let info_len = 256 * 1024 + 1;
        let payload = "i".repeat(info_len);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let body = payload.clone();
        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            let mut req = [0u8; 64];
            let _ = s.read(&mut req).expect("read info");
            let header = format!("${}\r\n", body.len());
            s.write_all(header.as_bytes()).expect("write header");
            s.write_all(body.as_bytes()).expect("write body");
            s.write_all(b"\r\n").expect("write crlf");
        });

        let mut client = RespClient::connect("127.0.0.1", port).expect("connect");
        let got = client.info().expect("info io").expect("info ok");
        assert_eq!(got.len(), info_len);
        assert_eq!(got, payload);
        server.join().expect("server");
    }
}
