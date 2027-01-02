//! Wire protocol encoding and decoding; pure.
//!
//! Frame layout, opcodes, status codes and the `HELLO` payload follow
//! `docs/protocol.md`. Every number on the wire is little-endian.
//!
//! The parsers take untrusted network bytes: they never panic, never index
//! out of bounds, check every length before using it, and only allocate for
//! bytes that are already present in the input buffer.

use emberkv_hash::{Class, KEY_MAX, VAL_MAX};

/// Protocol version returned in `HELLO`.
pub const PROTO_VER: u32 = 1;
/// Smallest request `frame_len`: size of the fixed request part.
pub const FRAME_REQ_MIN: u32 = 12;
/// Largest request `frame_len`.
pub const FRAME_REQ_MAX: u32 = 1_048_576;
/// Smallest response `frame_len`: size of the fixed response part.
pub const FRAME_RESP_MIN: u32 = 8;

/// Largest response payload: a response `frame_len` above
/// `FRAME_RESP_MIN + FRAME_RESP_PAYLOAD_MAX` closes the connection
/// (`docs/protocol.md` section 1).
const FRAME_RESP_PAYLOAD_MAX: u32 = 65_536;
/// Largest response `frame_len`.
const FRAME_RESP_MAX: u32 = FRAME_RESP_MIN + FRAME_RESP_PAYLOAD_MAX;

/// Size of the `frame_len` prefix in front of every frame body.
const FRAME_PREFIX_LEN: usize = 4;
/// `FRAME_REQ_MIN` as a buffer length.
const FRAME_REQ_MIN_LEN: usize = FRAME_REQ_MIN as usize;
/// `FRAME_RESP_MIN` as a buffer length.
const FRAME_RESP_MIN_LEN: usize = FRAME_RESP_MIN as usize;
/// Reserved bytes after `status` in a response; written as zero.
const RESP_RESERVED_LEN: usize = 3;
/// Length of the `HELLO` payload.
const HELLO_PAYLOAD_LEN: usize = 24;
/// Value of the reserved field of the `HELLO` payload.
const HELLO_RESERVED: u16 = 0;

/// Command codes (`docs/protocol.md` section 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Opcode {
    Hello = 0,
    Get = 1,
    Put = 2,
    Delete = 3,
    Stats = 4,
}

/// Status codes (`docs/protocol.md` section 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Ok = 0,
    NotFound = 1,
    ErrFull = 2,
    ErrTooLarge = 3,
    ErrBadRequest = 4,
    ErrWrongShard = 5,
    ErrCorrupt = 6,
    ErrShuttingDown = 7,
    ErrNotReady = 8,
}

impl Opcode {
    const ALL: [Opcode; 5] = [
        Opcode::Hello,
        Opcode::Get,
        Opcode::Put,
        Opcode::Delete,
        Opcode::Stats,
    ];

    fn from_code(code: u8) -> Option<Opcode> {
        Opcode::ALL.into_iter().find(|op| *op as u8 == code)
    }

    /// GET, PUT and DELETE carry a key; `HELLO` and `STATS` do not.
    fn has_key(self) -> bool {
        matches!(self, Opcode::Get | Opcode::Put | Opcode::Delete)
    }

    /// Only PUT carries a value.
    fn has_value(self) -> bool {
        self == Opcode::Put
    }

    /// GET, PUT and DELETE act on a class; `HELLO` and `STATS` do not. These
    /// are exactly the commands that carry a key.
    fn has_class(self) -> bool {
        self.has_key()
    }

    /// The class carried on the wire for this command. Commands without a
    /// class (`HELLO`, `STATS`) always carry class byte 0, i.e. `Class::Cache`,
    /// whatever `class` the caller passed.
    fn wire_class(self, class: Class) -> Class {
        if self.has_class() {
            class
        } else {
            Class::Cache
        }
    }
}

impl Status {
    const ALL: [Status; 9] = [
        Status::Ok,
        Status::NotFound,
        Status::ErrFull,
        Status::ErrTooLarge,
        Status::ErrBadRequest,
        Status::ErrWrongShard,
        Status::ErrCorrupt,
        Status::ErrShuttingDown,
        Status::ErrNotReady,
    ];

    fn from_code(code: u8) -> Option<Status> {
        Status::ALL.into_iter().find(|status| *status as u8 == code)
    }
}

/// Bounds-checked little-endian reader over a byte slice. Every read returns
/// `None` instead of running past the end.
struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Reader { rest: buf }
    }

    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.rest.split_at_checked(len)?;
        self.rest = tail;
        Some(head)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn u8(&mut self) -> Option<u8> {
        self.array::<1>().map(u8::from_le_bytes)
    }

    fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }

    fn rest(self) -> &'a [u8] {
        self.rest
    }
}

/// Cuts the body of one frame whose `frame_len` must lie in `min..=max`.
/// The bound check needs only the 4-byte prefix, so an out-of-range length is
/// `Fatal` before its body arrives.
fn cut_frame(buf: &[u8], min: u32, max: u32) -> Parsed<&[u8]> {
    let mut r = Reader::new(buf);
    let Some(frame_len) = r.u32() else {
        return Parsed::NeedMore;
    };
    if frame_len < min || frame_len > max {
        return Parsed::Fatal;
    }
    let Ok(body_len) = usize::try_from(frame_len) else {
        return Parsed::Fatal;
    };
    let Some(consumed) = FRAME_PREFIX_LEN.checked_add(body_len) else {
        return Parsed::Fatal;
    };
    match r.take(body_len) {
        Some(body) => Parsed::Frame {
            frame: body,
            consumed,
        },
        None => Parsed::NeedMore,
    }
}

/// Decodes a request body of at least `FRAME_REQ_MIN` bytes. `None` only if
/// the body is shorter than the fixed part, which `cut_frame` rules out.
fn decode_request(body: &[u8]) -> Option<Result<RequestFrame, (u32, Status)>> {
    let mut r = Reader::new(body);
    let opcode = r.u8()?;
    let class = r.u8()?;
    let key_len = usize::from(r.u16()?);
    let req_id = r.u32()?;
    let ttl_s = r.u32()?;
    let rest = r.rest();

    let bad = Err((req_id, Status::ErrBadRequest));
    // Bad-request conditions first, in the order of docs/protocol.md section 3.
    let Some(opcode) = Opcode::from_code(opcode) else {
        return Some(bad);
    };
    let Some(class) = Class::from_code(class) else {
        return Some(bad);
    };
    let Some((key, value)) = rest.split_at_checked(key_len) else {
        return Some(bad);
    };
    if opcode.has_key() == key.is_empty() {
        // Empty key on a command that needs one, or a key on HELLO / STATS.
        return Some(bad);
    }
    if !opcode.has_value() && !value.is_empty() {
        return Some(bad);
    }
    if key.len() > KEY_MAX || value.len() > VAL_MAX {
        return Some(Err((req_id, Status::ErrTooLarge)));
    }
    Some(Ok(RequestFrame {
        opcode,
        // HELLO and STATS accept class byte 0 or 1: rejecting 1 would add an
        // ERR_BAD_REQUEST case that docs/protocol.md section 3 does not list
        // (INV-23). An unknown class byte (2 and up) was rejected above. The
        // decoded class of these two commands is always `Class::Cache`, the
        // class byte 0 they are specified to carry.
        class: opcode.wire_class(class),
        req_id,
        ttl_s,
        key: key.to_vec(),
        value: value.to_vec(),
    }))
}

/// Decodes a response body of at least `FRAME_RESP_MIN` bytes. `None` for an
/// unknown status code (or a body shorter than the fixed part).
fn decode_response(body: &[u8]) -> Option<ResponseFrame> {
    let mut r = Reader::new(body);
    let status = Status::from_code(r.u8()?)?;
    // Reserved bytes are written as zero and ignored on input.
    r.take(RESP_RESERVED_LEN)?;
    let req_id = r.u32()?;
    Some(ResponseFrame {
        status,
        req_id,
        payload: r.rest().to_vec(),
    })
}

/// `frame_len` for a body of `fixed + a + b` bytes, saturated at `u32::MAX`.
fn frame_len_of(fixed: usize, a: usize, b: usize) -> u32 {
    let len = fixed.saturating_add(a).saturating_add(b);
    u32::try_from(len).unwrap_or(u32::MAX)
}

/// A decoded request frame. Commands without a class (`HELLO`, `STATS`)
/// carry class byte 0, i.e. `Class::Cache`. `ttl_s` is kept as received;
/// users ignore it for commands other than PUT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestFrame {
    pub opcode: Opcode,
    pub class: Class,
    pub req_id: u32,
    pub ttl_s: u32,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
}

/// A decoded response frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseFrame {
    pub status: Status,
    pub req_id: u32,
    pub payload: Vec<u8>,
}

/// Payload of a `HELLO` response (`docs/protocol.md` section 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub proto_ver: u32,
    pub shard_id: u16,
    pub nshards: u16,
    pub hash_seed: u64,
    pub key_max: u16,
    pub val_max: u32,
}

impl Hello {
    /// Appends exactly `HELLO_PAYLOAD_LEN` (24) bytes to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.reserve(HELLO_PAYLOAD_LEN);
        out.extend_from_slice(&self.proto_ver.to_le_bytes());
        out.extend_from_slice(&self.shard_id.to_le_bytes());
        out.extend_from_slice(&self.nshards.to_le_bytes());
        out.extend_from_slice(&self.hash_seed.to_le_bytes());
        out.extend_from_slice(&self.key_max.to_le_bytes());
        out.extend_from_slice(&HELLO_RESERVED.to_le_bytes());
        out.extend_from_slice(&self.val_max.to_le_bytes());
    }

    /// `None` unless `payload` is exactly `HELLO_PAYLOAD_LEN` (24) bytes long
    /// and the reserved field is 0 (`docs/protocol.md` section 4).
    /// Other field values are returned as received.
    pub fn decode(payload: &[u8]) -> Option<Hello> {
        if payload.len() != HELLO_PAYLOAD_LEN {
            return None;
        }
        let mut r = Reader::new(payload);
        let proto_ver = r.u32()?;
        let shard_id = r.u16()?;
        let nshards = r.u16()?;
        let hash_seed = r.u64()?;
        let key_max = r.u16()?;
        if r.u16()? != HELLO_RESERVED {
            return None;
        }
        let val_max = r.u32()?;
        Some(Hello {
            proto_ver,
            shard_id,
            nshards,
            hash_seed,
            key_max,
            val_max,
        })
    }
}

/// Result of cutting one frame off the front of a byte buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed<T> {
    /// The buffer does not yet hold a whole frame.
    NeedMore,
    /// One whole frame; `consumed` bytes (length prefix included) belong to it.
    Frame { frame: T, consumed: usize },
    /// The frame is malformed beyond recovery: the connection must be closed.
    Fatal,
}

/// Cuts one request frame off the front of `buf`.
///
/// - `NeedMore`: the buffer does not yet hold the whole frame.
/// - `Fatal`: `frame_len` is below `FRAME_REQ_MIN` or above `FRAME_REQ_MAX`.
/// - `Frame` with `Err((req_id, status))`: the frame is whole but a field is
///   wrong. `ERR_BAD_REQUEST` for an unknown opcode or class, `key_len` past
///   the body, an empty key on a command that needs one, a key on `HELLO` or
///   `STATS`, or bytes after the key on a command without a value;
///   `ERR_TOO_LARGE` for a key above `KEY_MAX` or a value above `VAL_MAX`.
///   Bad-request conditions are checked first. `consumed` covers the whole
///   frame, so the next frame can still be cut.
pub fn parse_request(buf: &[u8]) -> Parsed<Result<RequestFrame, (u32, Status)>> {
    match cut_frame(buf, FRAME_REQ_MIN, FRAME_REQ_MAX) {
        Parsed::NeedMore => Parsed::NeedMore,
        Parsed::Fatal => Parsed::Fatal,
        Parsed::Frame { frame, consumed } => match decode_request(frame) {
            Some(frame) => Parsed::Frame { frame, consumed },
            None => Parsed::Fatal,
        },
    }
}

/// Cuts one response frame off the front of `buf`.
///
/// `Fatal` when `frame_len` is below `FRAME_RESP_MIN` or above
/// `FRAME_RESP_MIN + 65 536`, or when the status code is unknown.
pub fn parse_response(buf: &[u8]) -> Parsed<ResponseFrame> {
    match cut_frame(buf, FRAME_RESP_MIN, FRAME_RESP_MAX) {
        Parsed::NeedMore => Parsed::NeedMore,
        Parsed::Fatal => Parsed::Fatal,
        Parsed::Frame { frame, consumed } => match decode_response(frame) {
            Some(frame) => Parsed::Frame { frame, consumed },
            None => Parsed::Fatal,
        },
    }
}

/// Appends the request frame `r`, length prefix included, to `out`.
///
/// `HELLO` and `STATS` always get class byte 0, whatever `r.class` holds.
/// Key and value are written as given; no limit is checked here. A key longer
/// than `u16::MAX` bytes saturates `key_len` (the peer then sees an oversized
/// key or trailing bytes and rejects the frame), and a body longer than
/// `u32::MAX` bytes saturates `frame_len` (the peer closes the connection).
pub fn encode_request(r: &RequestFrame, out: &mut Vec<u8>) {
    let frame_len = frame_len_of(FRAME_REQ_MIN_LEN, r.key.len(), r.value.len());
    let key_len = u16::try_from(r.key.len()).unwrap_or(u16::MAX);
    out.reserve(
        FRAME_PREFIX_LEN
            .saturating_add(FRAME_REQ_MIN_LEN)
            .saturating_add(r.key.len())
            .saturating_add(r.value.len()),
    );
    out.extend_from_slice(&frame_len.to_le_bytes());
    out.push(r.opcode as u8);
    out.push(r.opcode.wire_class(r.class).code());
    out.extend_from_slice(&key_len.to_le_bytes());
    out.extend_from_slice(&r.req_id.to_le_bytes());
    out.extend_from_slice(&r.ttl_s.to_le_bytes());
    out.extend_from_slice(&r.key);
    out.extend_from_slice(&r.value);
}

/// Appends the response frame `r`, length prefix included, to `out`.
///
/// The payload is written as given; a payload above the response limit makes
/// the peer close the connection.
pub fn encode_response(r: &ResponseFrame, out: &mut Vec<u8>) {
    let frame_len = frame_len_of(FRAME_RESP_MIN_LEN, r.payload.len(), 0);
    out.reserve(
        FRAME_PREFIX_LEN
            .saturating_add(FRAME_RESP_MIN_LEN)
            .saturating_add(r.payload.len()),
    );
    let mut header = [0; FRAME_PREFIX_LEN + FRAME_RESP_MIN_LEN];
    header[..FRAME_PREFIX_LEN].copy_from_slice(&frame_len.to_le_bytes());
    header[FRAME_PREFIX_LEN] = r.status as u8;
    header[FRAME_PREFIX_LEN + 1 + RESP_RESERVED_LEN..].copy_from_slice(&r.req_id.to_le_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(&r.payload);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixed seed of the random buffer generator.
    const GEN_SEED: u64 = 0x5EED_0000_0002_0007;
    /// Number of random buffers fed to the parsers (criterion 6).
    const RANDOM_BUFFERS: usize = 100_000;
    /// Largest random buffer length.
    const RANDOM_BUF_MAX: usize = 600;
    /// Largest random key length in structured random buffers (above `KEY_MAX`).
    const RANDOM_KEY_LEN_MAX: usize = 300;
    /// Largest random opcode / class / status byte in structured buffers.
    const RANDOM_CODE_MAX: usize = 10;
    /// Size of the `frame_len` prefix in tests that build frames by hand.
    const PREFIX: usize = 4;

    /// SplitMix64: a tiny deterministic generator for test inputs.
    struct Gen(u64);

    impl Gen {
        const GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
        const MIX1: u64 = 0xBF58_476D_1CE4_E5B9;
        const MIX2: u64 = 0x94D0_49BB_1331_11EB;

        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(Self::GAMMA);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(Self::MIX1);
            z = (z ^ (z >> 27)).wrapping_mul(Self::MIX2);
            z ^ (z >> 31)
        }

        /// Uniform-ish value in `0..=max`.
        fn upto(&mut self, max: usize) -> usize {
            let span = (max as u64).checked_add(1).expect("span fits u64");
            (self.next() % span) as usize
        }

        fn bytes(&mut self, len: usize) -> Vec<u8> {
            (0..len).map(|_| self.next() as u8).collect()
        }
    }

    const ALL_OPCODES: [Opcode; 5] = [
        Opcode::Hello,
        Opcode::Get,
        Opcode::Put,
        Opcode::Delete,
        Opcode::Stats,
    ];

    const ALL_STATUSES: [Status; 9] = [
        Status::Ok,
        Status::NotFound,
        Status::ErrFull,
        Status::ErrTooLarge,
        Status::ErrBadRequest,
        Status::ErrWrongShard,
        Status::ErrCorrupt,
        Status::ErrShuttingDown,
        Status::ErrNotReady,
    ];

    /// A valid request for `opcode`: key only where the command has one,
    /// value only for PUT.
    fn sample_request(opcode: Opcode, class: Class, req_id: u32) -> RequestFrame {
        let (key, value) = match opcode {
            Opcode::Hello | Opcode::Stats => (Vec::new(), Vec::new()),
            Opcode::Get | Opcode::Delete => (b"user:42".to_vec(), Vec::new()),
            Opcode::Put => (b"user:42".to_vec(), b"some value bytes".to_vec()),
        };
        let class = match opcode {
            Opcode::Hello | Opcode::Stats => Class::Cache,
            _ => class,
        };
        RequestFrame {
            opcode,
            class,
            req_id,
            ttl_s: 0x0102_0304,
            key,
            value,
        }
    }

    fn sample_hello() -> Hello {
        Hello {
            proto_ver: PROTO_VER,
            shard_id: 0xA1B2,
            nshards: 0xC3D4,
            hash_seed: 0x0123_4567_89AB_CDEF,
            key_max: KEY_MAX as u16,
            val_max: VAL_MAX as u32,
        }
    }

    fn enc_req(r: &RequestFrame) -> Vec<u8> {
        let mut out = Vec::new();
        encode_request(r, &mut out);
        out
    }

    fn enc_resp(r: &ResponseFrame) -> Vec<u8> {
        let mut out = Vec::new();
        encode_response(r, &mut out);
        out
    }

    /// A request frame built by hand; `tail` is the key followed by the value.
    fn raw_request(opcode: u8, class: u8, key_len: u16, req_id: u32, tail: &[u8]) -> Vec<u8> {
        let frame_len = FRAME_REQ_MIN as usize + tail.len();
        let mut out = Vec::new();
        out.extend_from_slice(&(frame_len as u32).to_le_bytes());
        out.push(opcode);
        out.push(class);
        out.extend_from_slice(&key_len.to_le_bytes());
        out.extend_from_slice(&req_id.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(tail);
        out
    }

    /// A response frame built by hand.
    fn raw_response(status: u8, req_id: u32, payload: &[u8]) -> Vec<u8> {
        let frame_len = FRAME_RESP_MIN as usize + payload.len();
        let mut out = Vec::new();
        out.extend_from_slice(&(frame_len as u32).to_le_bytes());
        out.push(status);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(&req_id.to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// Only the `frame_len` prefix of a frame.
    fn prefix_only(frame_len: u32) -> Vec<u8> {
        frame_len.to_le_bytes().to_vec()
    }

    fn expect_err(buf: &[u8]) -> (u32, Status, usize) {
        match parse_request(buf) {
            Parsed::Frame {
                frame: Err((req_id, status)),
                consumed,
            } => (req_id, status, consumed),
            other => panic!("expected an error frame, got {other:?}"),
        }
    }

    // Criterion 1.
    #[test]
    fn request_roundtrip_every_opcode() {
        let mut req_id = 7;
        for opcode in ALL_OPCODES {
            for class in [Class::Cache, Class::Durable] {
                req_id += 1;
                let r = sample_request(opcode, class, req_id);
                let bytes = enc_req(&r);
                assert_eq!(
                    parse_request(&bytes),
                    Parsed::Frame {
                        frame: Ok(r.clone()),
                        consumed: bytes.len()
                    },
                    "{opcode:?} {class:?}"
                );
            }
        }
        // PUT with an empty value, and with limits reached exactly.
        for (key_len, val_len) in [(1, 0), (KEY_MAX, VAL_MAX)] {
            let r = RequestFrame {
                opcode: Opcode::Put,
                class: Class::Cache,
                req_id: u32::MAX,
                ttl_s: u32::MAX,
                key: vec![b'k'; key_len],
                value: vec![b'v'; val_len],
            };
            let bytes = enc_req(&r);
            assert_eq!(
                bytes.len(),
                PREFIX + FRAME_REQ_MIN as usize + key_len + val_len
            );
            assert_eq!(
                parse_request(&bytes),
                Parsed::Frame {
                    frame: Ok(r),
                    consumed: bytes.len()
                }
            );
        }
    }

    // Criterion 1.
    #[test]
    fn request_encoding_matches_protocol_layout() {
        let r = RequestFrame {
            opcode: Opcode::Put,
            class: Class::Durable,
            req_id: 0x1122_3344,
            ttl_s: 0x5566_7788,
            key: b"ab".to_vec(),
            value: b"xyz".to_vec(),
        };
        let expected = [
            17, 0, 0, 0, // frame_len = 12 + 2 + 3
            2, // opcode PUT
            1, // class durable
            2, 0, // key_len
            0x44, 0x33, 0x22, 0x11, // req_id
            0x88, 0x77, 0x66, 0x55, // ttl_s
            b'a', b'b', b'x', b'y', b'z',
        ];
        assert_eq!(enc_req(&r), expected);
    }

    // Criterion 1.
    #[test]
    fn ttl_is_kept_on_every_command() {
        for opcode in ALL_OPCODES {
            let mut r = sample_request(opcode, Class::Cache, 1);
            r.ttl_s = 0xDEAD_BEEF;
            let bytes = enc_req(&r);
            match parse_request(&bytes) {
                Parsed::Frame { frame: Ok(f), .. } => assert_eq!(f.ttl_s, 0xDEAD_BEEF),
                other => panic!("{opcode:?}: {other:?}"),
            }
        }
    }

    // Criterion 1.
    #[test]
    fn response_roundtrip_every_status() {
        let mut hello = Vec::new();
        sample_hello().encode(&mut hello);
        let payloads: [Vec<u8>; 4] = [
            Vec::new(),
            b"value".to_vec(),
            hello,
            vec![0xAB; FRAME_RESP_PAYLOAD_MAX as usize],
        ];
        let mut req_id = 100;
        for status in ALL_STATUSES {
            for payload in &payloads {
                req_id += 1;
                let r = ResponseFrame {
                    status,
                    req_id,
                    payload: payload.clone(),
                };
                let bytes = enc_resp(&r);
                assert_eq!(
                    bytes.len(),
                    PREFIX + FRAME_RESP_MIN as usize + payload.len()
                );
                assert_eq!(
                    parse_response(&bytes),
                    Parsed::Frame {
                        frame: r.clone(),
                        consumed: bytes.len()
                    }
                );
            }
        }
    }

    // Criterion 1.
    #[test]
    fn response_encoding_matches_protocol_layout() {
        let r = ResponseFrame {
            status: Status::NotFound,
            req_id: 0x0A0B_0C0D,
            payload: b"pq".to_vec(),
        };
        let expected = [
            10, 0, 0, 0, // frame_len = 8 + 2
            1, // status NOT_FOUND
            0, 0, 0, // reserved
            0x0D, 0x0C, 0x0B, 0x0A, // req_id
            b'p', b'q',
        ];
        assert_eq!(enc_resp(&r), expected);
    }

    // Criterion 2.
    #[test]
    fn request_byte_by_byte() {
        for opcode in ALL_OPCODES {
            let r = sample_request(opcode, Class::Cache, 9);
            let bytes = enc_req(&r);
            for end in 0..bytes.len() {
                assert_eq!(
                    parse_request(&bytes[..end]),
                    Parsed::NeedMore,
                    "{opcode:?} {end}"
                );
            }
            assert_eq!(
                parse_request(&bytes),
                Parsed::Frame {
                    frame: Ok(r),
                    consumed: bytes.len()
                }
            );
        }
    }

    // Criterion 2.
    #[test]
    fn response_byte_by_byte() {
        let r = ResponseFrame {
            status: Status::Ok,
            req_id: 3,
            payload: b"hello world".to_vec(),
        };
        let bytes = enc_resp(&r);
        for end in 0..bytes.len() {
            assert_eq!(parse_response(&bytes[..end]), Parsed::NeedMore, "{end}");
        }
        assert_eq!(
            parse_response(&bytes),
            Parsed::Frame {
                frame: r,
                consumed: bytes.len()
            }
        );
    }

    // Criterion 3.
    #[test]
    fn two_glued_requests() {
        let a = sample_request(Opcode::Put, Class::Cache, 1);
        let b = sample_request(Opcode::Get, Class::Durable, 2);
        let a_bytes = enc_req(&a);
        let mut buf = a_bytes.clone();
        encode_request(&b, &mut buf);
        let b_len = buf.len() - a_bytes.len();

        assert_eq!(
            parse_request(&buf),
            Parsed::Frame {
                frame: Ok(a),
                consumed: a_bytes.len()
            }
        );
        assert_eq!(
            parse_request(&buf[a_bytes.len()..]),
            Parsed::Frame {
                frame: Ok(b),
                consumed: b_len
            }
        );
    }

    // Criterion 3.
    #[test]
    fn two_glued_responses() {
        let a = ResponseFrame {
            status: Status::Ok,
            req_id: 1,
            payload: b"first".to_vec(),
        };
        let b = ResponseFrame {
            status: Status::ErrFull,
            req_id: 2,
            payload: Vec::new(),
        };
        let a_bytes = enc_resp(&a);
        let mut buf = a_bytes.clone();
        encode_response(&b, &mut buf);
        let b_len = buf.len() - a_bytes.len();

        assert_eq!(
            parse_response(&buf),
            Parsed::Frame {
                frame: a,
                consumed: a_bytes.len()
            }
        );
        assert_eq!(
            parse_response(&buf[a_bytes.len()..]),
            Parsed::Frame {
                frame: b,
                consumed: b_len
            }
        );
    }

    // Criterion 4.
    #[test]
    fn request_frame_len_out_of_range_is_fatal() {
        for frame_len in [0, 1, FRAME_REQ_MIN - 1, FRAME_REQ_MAX + 1, u32::MAX] {
            // Decided from the prefix alone, before the body arrives.
            assert_eq!(
                parse_request(&prefix_only(frame_len)),
                Parsed::Fatal,
                "{frame_len}"
            );
            let mut buf = prefix_only(frame_len);
            buf.extend_from_slice(&[0; 32]);
            assert_eq!(parse_request(&buf), Parsed::Fatal, "{frame_len}");
        }
        // Both ends of the range are accepted: they wait for the body.
        for frame_len in [FRAME_REQ_MIN, FRAME_REQ_MAX] {
            assert_eq!(parse_request(&prefix_only(frame_len)), Parsed::NeedMore);
        }
    }

    // Criterion 4.
    #[test]
    fn response_frame_len_out_of_range_is_fatal() {
        let limit = FRAME_RESP_MIN + FRAME_RESP_PAYLOAD_MAX;
        for frame_len in [0, 1, FRAME_RESP_MIN - 1, limit + 1, u32::MAX] {
            assert_eq!(
                parse_response(&prefix_only(frame_len)),
                Parsed::Fatal,
                "{frame_len}"
            );
            let mut buf = prefix_only(frame_len);
            buf.extend_from_slice(&[0; 32]);
            assert_eq!(parse_response(&buf), Parsed::Fatal, "{frame_len}");
        }
        for frame_len in [FRAME_RESP_MIN, limit] {
            assert_eq!(parse_response(&prefix_only(frame_len)), Parsed::NeedMore);
        }
    }

    // Criterion 4, pinned to docs/protocol.md section 1 with literal numbers
    // (independent of the crate's constants): the largest valid response
    // frame_len is 8 + 65 536 = 65 544.
    #[test]
    fn response_limit_matches_protocol_literals() {
        assert_eq!(parse_response(&prefix_only(65_544)), Parsed::NeedMore);
        assert_eq!(parse_response(&prefix_only(65_545)), Parsed::Fatal);
        assert_eq!(parse_response(&prefix_only(7)), Parsed::Fatal);
        assert_eq!(parse_response(&prefix_only(8)), Parsed::NeedMore);

        // A whole frame of exactly 65 544 body bytes is cut.
        let payload = vec![0x5A; 65_536];
        let buf = raw_response(Status::Ok as u8, 0x1234_5678, &payload);
        assert_eq!(buf.len(), 4 + 65_544);
        assert_eq!(
            parse_response(&buf),
            Parsed::Frame {
                frame: ResponseFrame {
                    status: Status::Ok,
                    req_id: 0x1234_5678,
                    payload,
                },
                consumed: 4 + 65_544
            }
        );
    }

    // Criterion 1 / contract: HELLO and STATS always carry class byte 0 on the
    // wire, whatever class the RequestFrame holds.
    #[test]
    fn keyless_commands_encode_class_byte_zero() {
        for opcode in [Opcode::Hello, Opcode::Stats] {
            for class in [Class::Cache, Class::Durable] {
                let r = RequestFrame {
                    opcode,
                    class,
                    req_id: 0x0BAD_CAFE,
                    ttl_s: 0,
                    key: Vec::new(),
                    value: Vec::new(),
                };
                let bytes = enc_req(&r);
                assert_eq!(bytes[PREFIX + 1], 0, "{opcode:?} {class:?}");
                assert_eq!(
                    bytes,
                    raw_request(opcode as u8, 0, 0, 0x0BAD_CAFE, b""),
                    "{opcode:?} {class:?}"
                );
            }
        }
        // Commands with a class still write the class they hold.
        for opcode in [Opcode::Get, Opcode::Put, Opcode::Delete] {
            let bytes = enc_req(&sample_request(opcode, Class::Durable, 1));
            assert_eq!(bytes[PREFIX + 1], Class::Durable.code(), "{opcode:?}");
        }
    }

    // Criterion 1 / 5 / contract: HELLO and STATS accept class byte 0 or 1 and
    // always decode as Class::Cache; a class byte of 2 or more is a bad request.
    #[test]
    fn keyless_commands_decode_class_as_cache() {
        for opcode in [Opcode::Hello, Opcode::Stats] {
            for class_byte in [0, 1] {
                let buf = raw_request(opcode as u8, class_byte, 0, 0x7E57_C1A5, b"");
                assert_eq!(
                    parse_request(&buf),
                    Parsed::Frame {
                        frame: Ok(RequestFrame {
                            opcode,
                            class: Class::Cache,
                            req_id: 0x7E57_C1A5,
                            ttl_s: 0,
                            key: Vec::new(),
                            value: Vec::new(),
                        }),
                        consumed: buf.len()
                    },
                    "{opcode:?} class byte {class_byte}"
                );
            }
            for class_byte in [2, 3, 0x80, 0xFF] {
                let buf = raw_request(opcode as u8, class_byte, 0, 0x3C4B_5A69, b"");
                assert_eq!(
                    expect_err(&buf),
                    (0x3C4B_5A69, Status::ErrBadRequest, buf.len()),
                    "{opcode:?} class byte {class_byte}"
                );
            }
        }
        // Commands with a class keep the class they carry.
        for opcode in [Opcode::Get, Opcode::Delete] {
            let buf = raw_request(opcode as u8, 1, 1, 9, b"k");
            match parse_request(&buf) {
                Parsed::Frame { frame: Ok(f), .. } => assert_eq!(f.class, Class::Durable),
                other => panic!("{opcode:?}: {other:?}"),
            }
        }
    }

    // Contract of parse_response: an unknown status code is Fatal.
    #[test]
    fn response_unknown_status_is_fatal() {
        for status in [9, 10, 0x7F, 0xFF] {
            assert_eq!(
                parse_response(&raw_response(status, 5, b"x")),
                Parsed::Fatal
            );
        }
        for status in ALL_STATUSES {
            assert!(matches!(
                parse_response(&raw_response(status as u8, 5, b"x")),
                Parsed::Frame { .. }
            ));
        }
    }

    // Criterion 5.
    #[test]
    fn bad_request_carries_req_id() {
        let get = Opcode::Get as u8;
        let put = Opcode::Put as u8;
        let delete = Opcode::Delete as u8;
        let hello = Opcode::Hello as u8;
        let stats = Opcode::Stats as u8;
        // (name, opcode, class, key_len, req_id, key and value bytes).
        type Case = (&'static str, u8, u8, u16, u32, &'static [u8]);
        // Every req_id is distinct and has bits set in all four bytes.
        let cases: [Case; 16] = [
            ("unknown opcode", 5, 0, 1, 0x1F2E_3D4C, b"k"),
            ("unknown opcode 0xFF", 0xFF, 0, 1, 0xA1B2_C3D4, b"k"),
            ("unknown class", get, 2, 1, 0x5B6A_7988, b"k"),
            ("unknown class 0xFF", put, 0xFF, 1, 0xE5D4_C3B2, b"kv"),
            ("key_len past body", get, 0, 4, 0x0F1E_2D3C, b"abc"),
            ("key_len past body, put", put, 0, 9, 0x9786_A5B4, b"abc"),
            ("key_len 0 on GET", get, 0, 0, 0x4C5D_6E7F, b""),
            ("key_len 0 on PUT", put, 0, 0, 0xC0DE_D00D, b"v"),
            ("key_len 0 on DELETE", delete, 1, 0, 0x8899_AABB, b""),
            ("key_len on STATS", stats, 0, 1, 0x7766_5544, b"k"),
            ("key_len on HELLO", hello, 0, 1, 0x3355_77AA, b"k"),
            ("trailing byte on GET", get, 0, 1, 0xF0E1_D2C3, b"kx"),
            ("trailing byte on DELETE", delete, 0, 1, 0x6A7B_8C9D, b"kx"),
            ("trailing byte on HELLO", hello, 0, 0, 0xDEAD_BEEF, b"x"),
            ("trailing byte on STATS", stats, 0, 0, 0x1357_9BDF, b"x"),
            ("unknown class on STATS", stats, 2, 0, 0x2468_ACE0, b""),
        ];
        for (name, opcode, class, key_len, req_id, tail) in cases {
            let buf = raw_request(opcode, class, key_len, req_id, tail);
            assert_eq!(
                expect_err(&buf),
                (req_id, Status::ErrBadRequest, buf.len()),
                "{name}"
            );
        }
    }

    // Criterion 5 with criterion 7: bad-request conditions win over too-large.
    #[test]
    fn bad_request_checked_before_too_large() {
        let big_key = vec![b'k'; KEY_MAX + 1];
        let big_len = big_key.len() as u16;
        let mut tail = big_key.clone();
        tail.push(b'x');
        let cases = [
            (
                raw_request(9, 0, big_len, 0x0102_0304, &big_key),
                0x0102_0304,
            ),
            (
                raw_request(Opcode::Put as u8, 3, big_len, 0x0506_0708, &big_key),
                0x0506_0708,
            ),
            (
                raw_request(Opcode::Get as u8, 0, big_len, 0x090A_0B0C, &tail),
                0x090A_0B0C,
            ),
            (
                raw_request(Opcode::Put as u8, 0, u16::MAX, 0x0D0E_0F10, &big_key),
                0x0D0E_0F10,
            ),
        ];
        for (buf, req_id) in cases {
            assert_eq!(expect_err(&buf), (req_id, Status::ErrBadRequest, buf.len()));
        }
    }

    /// Feeds `buf` to both parsers repeatedly and checks the structural
    /// guarantees; returns normally unless a parser panics or misbehaves.
    fn check_random_buffer(buf: &[u8]) {
        let mut rest = buf;
        loop {
            match parse_request(rest) {
                Parsed::NeedMore | Parsed::Fatal => break,
                Parsed::Frame { frame, consumed } => {
                    assert!(consumed >= PREFIX + FRAME_REQ_MIN as usize);
                    assert!(consumed <= rest.len());
                    if let Ok(r) = frame {
                        // Re-encoding gives the input back, except that HELLO
                        // and STATS received with class byte 1 go out with 0.
                        let again = enc_req(&r);
                        let class_at = PREFIX + 1;
                        assert_eq!(again.len(), consumed);
                        assert_eq!(again[..class_at], rest[..class_at]);
                        assert_eq!(again[class_at + 1..], rest[class_at + 1..consumed]);
                        let expected_class = if matches!(r.opcode, Opcode::Hello | Opcode::Stats) {
                            0
                        } else {
                            rest[class_at]
                        };
                        assert_eq!(again[class_at], expected_class);
                    }
                    rest = &rest[consumed..];
                }
            }
        }
        let mut rest = buf;
        loop {
            match parse_response(rest) {
                Parsed::NeedMore | Parsed::Fatal => break,
                Parsed::Frame { frame, consumed } => {
                    assert!(consumed >= PREFIX + FRAME_RESP_MIN as usize);
                    assert!(consumed <= rest.len());
                    // Reserved bytes are not checked on input, so compare
                    // everything but them.
                    let again = enc_resp(&frame);
                    assert_eq!(again.len(), consumed);
                    assert_eq!(again[..5], rest[..5]);
                    assert_eq!(again[8..], rest[8..consumed]);
                    rest = &rest[consumed..];
                }
            }
        }
        if let Some(h) = Hello::decode(buf) {
            let mut again = Vec::new();
            h.encode(&mut again);
            assert_eq!(again.len(), buf.len());
        }
    }

    // Criterion 6.
    #[test]
    fn random_buffers_never_panic() {
        let mut gen = Gen(GEN_SEED);
        for i in 0..RANDOM_BUFFERS {
            let len = gen.upto(RANDOM_BUF_MAX);
            let mut buf = gen.bytes(len);
            // Most buffers get a plausible header so the parsers get past the
            // length check and into the field checks.
            match i % 4 {
                0 => {}
                1 if len >= PREFIX => {
                    let frame_len = (len - PREFIX) as u32;
                    buf[..PREFIX].copy_from_slice(&frame_len.to_le_bytes());
                }
                _ if len >= PREFIX + FRAME_REQ_MIN as usize => {
                    let frame_len = gen.upto(len - PREFIX) as u32;
                    buf[..PREFIX].copy_from_slice(&frame_len.to_le_bytes());
                    buf[4] = gen.upto(RANDOM_CODE_MAX) as u8;
                    buf[5] = gen.upto(RANDOM_CODE_MAX) as u8;
                    let key_len = gen.upto(RANDOM_KEY_LEN_MAX) as u16;
                    buf[6..8].copy_from_slice(&key_len.to_le_bytes());
                }
                _ => {}
            }
            check_random_buffer(&buf);
        }
    }

    // Criterion 7.
    #[test]
    fn too_large_key_or_value_keeps_next_frame() {
        let next = sample_request(Opcode::Get, Class::Cache, 555);
        let oversized = [
            (vec![b'k'; KEY_MAX + 1], Vec::new()),
            (vec![b'k'; 1], vec![b'v'; VAL_MAX + 1]),
            (vec![b'k'; KEY_MAX + 1], vec![b'v'; VAL_MAX + 1]),
            (vec![b'k'; u16::MAX as usize], Vec::new()),
        ];
        for (i, (key, value)) in oversized.into_iter().enumerate() {
            let req_id = 0xBEEF_0000 + i as u32;
            let put = RequestFrame {
                opcode: Opcode::Put,
                class: Class::Cache,
                req_id,
                ttl_s: 0,
                key,
                value,
            };
            let mut buf = enc_req(&put);
            let first_len = buf.len();
            encode_request(&next, &mut buf);

            assert_eq!(
                parse_request(&buf),
                Parsed::Frame {
                    frame: Err((req_id, Status::ErrTooLarge)),
                    consumed: first_len
                },
                "case {i}"
            );
            assert_eq!(
                parse_request(&buf[first_len..]),
                Parsed::Frame {
                    frame: Ok(next.clone()),
                    consumed: buf.len() - first_len
                },
                "case {i}"
            );
        }
        // Largest frame allowed, value far beyond VAL_MAX: still too large.
        let value_len = FRAME_REQ_MAX as usize - FRAME_REQ_MIN as usize - 1;
        let mut tail = vec![b'k'];
        tail.resize(1 + value_len, b'v');
        let buf = raw_request(Opcode::Put as u8, 1, 1, 42, &tail);
        assert_eq!(expect_err(&buf), (42, Status::ErrTooLarge, buf.len()));
    }

    // Criterion 8.
    #[test]
    fn hello_roundtrip_and_length() {
        let h = sample_hello();
        let mut payload = Vec::new();
        h.encode(&mut payload);
        assert_eq!(payload.len(), 24);
        assert_eq!(Hello::decode(&payload), Some(h.clone()));

        assert_eq!(Hello::decode(&payload[..23]), None);
        let mut long = payload.clone();
        long.push(0);
        assert_eq!(Hello::decode(&long), None);
        assert_eq!(Hello::decode(&[]), None);

        // encode appends; it does not clear the buffer.
        let mut out = vec![0xEE];
        h.encode(&mut out);
        assert_eq!(out.len(), 25);
        assert_eq!(out[1..], payload[..]);
    }

    #[test]
    fn hello_decode_rejects_nonzero_reserved() {
        let mut payload = Vec::new();
        sample_hello().encode(&mut payload);
        for (offset, bit) in [(18, 0x01), (18, 0x80), (19, 0x01), (19, 0xFF)] {
            let mut bad = payload.clone();
            bad[offset] |= bit;
            assert_eq!(
                Hello::decode(&bad),
                None,
                "offset={offset} bit={bit:#x} must be rejected"
            );
        }
    }

    // Criterion 8.
    #[test]
    fn hello_encoding_matches_protocol_layout() {
        let h = Hello {
            proto_ver: 0x0403_0201,
            shard_id: 0x0605,
            nshards: 0x0807,
            hash_seed: 0x100F_0E0D_0C0B_0A09,
            key_max: 0x1211,
            val_max: 0x1817_1615,
        };
        let mut payload = Vec::new();
        h.encode(&mut payload);
        let expected = [
            0x01, 0x02, 0x03, 0x04, // proto_ver
            0x05, 0x06, // shard_id
            0x07, 0x08, // nshards
            0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x10, // hash_seed
            0x11, 0x12, // key_max
            0x00, 0x00, // reserved
            0x15, 0x16, 0x17, 0x18, // val_max
        ];
        assert_eq!(payload, expected);
    }

    // Criterion 9.
    #[test]
    fn codes_match_protocol_tables() {
        assert_eq!(Opcode::Hello as u8, 0);
        assert_eq!(Opcode::Get as u8, 1);
        assert_eq!(Opcode::Put as u8, 2);
        assert_eq!(Opcode::Delete as u8, 3);
        assert_eq!(Opcode::Stats as u8, 4);

        assert_eq!(Status::Ok as u8, 0);
        assert_eq!(Status::NotFound as u8, 1);
        assert_eq!(Status::ErrFull as u8, 2);
        assert_eq!(Status::ErrTooLarge as u8, 3);
        assert_eq!(Status::ErrBadRequest as u8, 4);
        assert_eq!(Status::ErrWrongShard as u8, 5);
        assert_eq!(Status::ErrCorrupt as u8, 6);
        assert_eq!(Status::ErrShuttingDown as u8, 7);
        assert_eq!(Status::ErrNotReady as u8, 8);

        // Protocol constants (docs/protocol.md section 1).
        assert_eq!(PROTO_VER, 1);
        assert_eq!(FRAME_REQ_MIN, 12);
        assert_eq!(FRAME_REQ_MAX, 1_048_576);
        assert_eq!(FRAME_RESP_MIN, 8);
    }
}
