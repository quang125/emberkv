//! Seeded protocol-layer robustness tests (Area 1: bytes from the network).
//!
//! Uses a small deterministic xoshiro256** generator (matching `emberkv-sim/src/rng.rs`)
//! with no external dependencies to fuzz `parse_request`, `parse_response`, `Hello::decode`,
//! split/merged streams, boundary lengths, and unknown opcodes/classes against `docs/protocol.md`.

use emberkv_hash::{Class, KEY_MAX, VAL_MAX};
use emberkv_proto::{
    encode_request, encode_response, parse_request, parse_response, Hello, Opcode, Parsed,
    RequestFrame, ResponseFrame, Status, FRAME_REQ_MAX, FRAME_REQ_MIN, FRAME_RESP_MIN, PROTO_VER,
};

/// Deterministic xoshiro256** PRNG seeded with splitmix64, matching `emberkv-sim::rng::Rng`.
#[derive(Clone)]
struct Rng {
    s: [u64; 4],
}

impl Rng {
    fn new(seed: u64) -> Self {
        let mut sm = seed;
        let mut s = [0u64; 4];
        for w in &mut s {
            sm = sm.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = sm;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            *w = z ^ (z >> 31);
        }
        Self { s }
    }

    fn next_u64(&mut self) -> u64 {
        let result = self.s[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }

    fn below(&mut self, n: u64) -> u64 {
        let threshold = n.wrapping_neg() % n;
        loop {
            let x = self.next_u64();
            if x >= threshold {
                return x % n;
            }
        }
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        for chunk in out.chunks_mut(8) {
            let b = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&b[..chunk.len()]);
        }
        out
    }
}

fn raw_request(
    frame_len: u32,
    opcode: u8,
    class: u8,
    key_len: u16,
    req_id: u32,
    ttl_s: u32,
    tail: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + tail.len());
    out.extend_from_slice(&frame_len.to_le_bytes());
    out.push(opcode);
    out.push(class);
    out.extend_from_slice(&key_len.to_le_bytes());
    out.extend_from_slice(&req_id.to_le_bytes());
    out.extend_from_slice(&ttl_s.to_le_bytes());
    out.extend_from_slice(tail);
    out
}

/// Independent oracle for `docs/protocol.md` sections 1-3 on a single complete request frame.
fn expected_request_outcome(
    frame_len: u32,
    opcode: u8,
    class: u8,
    key_len: u16,
    body_tail_len: usize,
) -> Option<Result<(), Status>> {
    if !(FRAME_REQ_MIN..=FRAME_REQ_MAX).contains(&frame_len) {
        return None; // Fatal
    }
    let has_key = matches!(opcode, 1..=3);
    let has_val = opcode == 2;
    if opcode > 4 || class > 1 {
        return Some(Err(Status::ErrBadRequest));
    }
    let klen = usize::from(key_len);
    if klen > body_tail_len {
        return Some(Err(Status::ErrBadRequest));
    }
    let vlen = body_tail_len - klen;
    if has_key && klen == 0 {
        return Some(Err(Status::ErrBadRequest));
    }
    if !has_key && klen != 0 {
        return Some(Err(Status::ErrBadRequest));
    }
    if !has_val && vlen != 0 {
        return Some(Err(Status::ErrBadRequest));
    }
    if klen > KEY_MAX || vlen > VAL_MAX {
        return Some(Err(Status::ErrTooLarge));
    }
    Some(Ok(()))
}

#[test]
fn hunt_proto_seeded_random_and_structured_requests() {
    let mut rng = Rng::new(0xA1E4_0001_0000_0001);

    // 1. 20,000 structured mutated frames checked against the protocol.md oracle.
    for case in 0..20_000u32 {
        let opcode = match rng.below(10) {
            0..=4 => rng.below(5) as u8,
            5 => 5,
            6 => 255,
            _ => rng.below(256) as u8,
        };
        let class = match rng.below(6) {
            0..=1 => 0,
            2..=3 => 1,
            4 => 2,
            _ => rng.below(256) as u8,
        };
        let klen: u16 = match rng.below(10) {
            0 => 0,
            1 => 1,
            2 => KEY_MAX as u16,
            3 => (KEY_MAX + 1) as u16,
            4 => u16::MAX,
            _ => rng.below(300) as u16,
        };
        let tail_len: usize = match rng.below(10) {
            0 => 0,
            1 => 1,
            2 => usize::from(klen).min(1024),
            3 => usize::from(klen).saturating_add(VAL_MAX).min(9000),
            4 => usize::from(klen).saturating_add(VAL_MAX + 1).min(9000),
            5 => usize::from(klen).saturating_sub(1).min(1024),
            _ => rng.below(1024) as usize,
        };
        let frame_len = match rng.below(20) {
            0 => 0,
            1 => FRAME_REQ_MIN - 1,
            2 => FRAME_REQ_MAX + 1,
            3 => u32::MAX,
            _ => FRAME_REQ_MIN + tail_len as u32,
        };
        let req_id = rng.next_u64() as u32;
        let ttl_s = rng.next_u64() as u32;
        let tail = rng.bytes(tail_len);
        let raw = raw_request(frame_len, opcode, class, klen, req_id, ttl_s, &tail);

        let want = expected_request_outcome(frame_len, opcode, class, klen, tail_len);
        match (parse_request(&raw), want) {
            (Parsed::Fatal, None) => {}
            (
                Parsed::Frame {
                    frame: Ok(f),
                    consumed,
                },
                Some(Ok(())),
            ) => {
                assert_eq!(consumed, raw.len(), "case {case}");
                assert_eq!(f.req_id, req_id, "case {case}");
                assert_eq!(f.ttl_s, ttl_s, "case {case}");
                assert_eq!(f.key.len(), usize::from(klen), "case {case}");
                assert_eq!(f.value.len(), tail_len - usize::from(klen), "case {case}");
            }
            (
                Parsed::Frame {
                    frame: Err((id, st)),
                    consumed,
                },
                Some(Err(want_st)),
            ) => {
                assert_eq!(consumed, raw.len(), "case {case}");
                assert_eq!(id, req_id, "case {case}");
                assert_eq!(st, want_st, "case {case}");
            }
            (got, want) => panic!(
                "case {case}: mismatch for frame_len={frame_len} op={opcode} class={class} klen={klen} tail={tail_len}: got {got:?}, want {want:?}"
            ),
        }

        // Truncations of valid-length frames must return NeedMore (never panic, never Frame).
        if want.is_some() && raw.len() > 4 {
            let cut = rng.below(raw.len() as u64) as usize;
            assert_eq!(
                parse_request(&raw[..cut]),
                Parsed::NeedMore,
                "case {case} cut={cut}"
            );
        }
    }

    // 2. 10,000 pure random buffers fed to parse_request, parse_response, Hello::decode.
    for _ in 0..10_000 {
        let len = rng.below(512) as usize;
        let buf = rng.bytes(len);
        let _ = parse_request(&buf);
        let _ = parse_response(&buf);
        let _ = Hello::decode(&buf);
    }
}

#[test]
fn hunt_proto_split_and_merged_request_streams() {
    let mut rng = Rng::new(0xA1E4_0002_0000_0002);
    let mut stream = Vec::new();
    let mut expected: Vec<Result<RequestFrame, (u32, Status)>> = Vec::new();

    for i in 0..500u32 {
        match rng.below(7) {
            0 => {
                let class = if rng.below(2) == 0 {
                    Class::Cache
                } else {
                    Class::Durable
                };
                let ttl_s = rng.next_u64() as u32;
                let klen = 1 + rng.below(KEY_MAX as u64) as usize;
                let key = rng.bytes(klen);
                let vlen = rng.below(512) as usize;
                let value = rng.bytes(vlen);
                let r = RequestFrame {
                    opcode: Opcode::Put,
                    class,
                    req_id: i,
                    ttl_s,
                    key,
                    value,
                };
                encode_request(&r, &mut stream);
                expected.push(Ok(r));
            }
            1 => {
                let klen = 1 + rng.below(32) as usize;
                let key = rng.bytes(klen);
                let r = RequestFrame {
                    opcode: Opcode::Get,
                    class: Class::Cache,
                    req_id: i,
                    ttl_s: 0,
                    key,
                    value: Vec::new(),
                };
                encode_request(&r, &mut stream);
                expected.push(Ok(r));
            }
            2 => {
                let klen = 1 + rng.below(32) as usize;
                let key = rng.bytes(klen);
                let r = RequestFrame {
                    opcode: Opcode::Delete,
                    class: Class::Durable,
                    req_id: i,
                    ttl_s: 0,
                    key,
                    value: Vec::new(),
                };
                encode_request(&r, &mut stream);
                expected.push(Ok(r));
            }
            3 => {
                let r = RequestFrame {
                    opcode: Opcode::Hello,
                    class: Class::Cache,
                    req_id: i,
                    ttl_s: 0,
                    key: Vec::new(),
                    value: Vec::new(),
                };
                encode_request(&r, &mut stream);
                expected.push(Ok(r));
            }
            4 => {
                let r = RequestFrame {
                    opcode: Opcode::Stats,
                    class: Class::Cache,
                    req_id: i,
                    ttl_s: 0,
                    key: Vec::new(),
                    value: Vec::new(),
                };
                encode_request(&r, &mut stream);
                expected.push(Ok(r));
            }
            5 => {
                // Unknown opcode (keeps stream framing intact).
                let bad = raw_request(FRAME_REQ_MIN + 3, 99, 0, 1, i, 0, b"abc");
                stream.extend_from_slice(&bad);
                expected.push(Err((i, Status::ErrBadRequest)));
            }
            _ => {
                // Oversized key inside a valid frame_len.
                let klen = KEY_MAX + 1;
                let tail = vec![b'k'; klen];
                let bad = raw_request(
                    FRAME_REQ_MIN + klen as u32,
                    Opcode::Get as u8,
                    0,
                    klen as u16,
                    i,
                    0,
                    &tail,
                );
                stream.extend_from_slice(&bad);
                expected.push(Err((i, Status::ErrTooLarge)));
            }
        }
    }

    // Feed stream in random tiny chunks (1..=37 bytes) and verify exact recovery.
    let mut buf = Vec::new();
    let mut pos = 0usize;
    let mut got = Vec::new();
    while pos < stream.len() {
        let take = (1 + rng.below(37) as usize).min(stream.len() - pos);
        buf.extend_from_slice(&stream[pos..pos + take]);
        pos += take;
        loop {
            match parse_request(&buf) {
                Parsed::NeedMore => break,
                Parsed::Fatal => panic!("unexpected Fatal at pos {pos}"),
                Parsed::Frame { frame, consumed } => {
                    buf.drain(..consumed);
                    got.push(frame);
                }
            }
        }
    }
    assert!(buf.is_empty());
    assert_eq!(got, expected);
}

#[test]
fn hunt_proto_exact_boundary_frames_and_responses() {
    // Max legal PUT (KEY_MAX + VAL_MAX).
    let max_put = RequestFrame {
        opcode: Opcode::Put,
        class: Class::Durable,
        req_id: u32::MAX,
        ttl_s: u32::MAX,
        key: vec![0xAA; KEY_MAX],
        value: vec![0x55; VAL_MAX],
    };
    let mut out = Vec::new();
    encode_request(&max_put, &mut out);
    assert_eq!(
        parse_request(&out),
        Parsed::Frame {
            frame: Ok(max_put),
            consumed: out.len()
        }
    );

    // Exact FRAME_REQ_MAX body with 1-byte key and huge value -> ErrTooLarge, not Fatal.
    let huge_val = vec![0x11; FRAME_REQ_MAX as usize - FRAME_REQ_MIN as usize - 1];
    let exact_max = raw_request(FRAME_REQ_MAX, Opcode::Put as u8, 0, 1, 42, 0, &{
        let mut t = Vec::with_capacity(1 + huge_val.len());
        t.push(b'k');
        t.extend_from_slice(&huge_val);
        t
    });
    assert_eq!(
        parse_request(&exact_max),
        Parsed::Frame {
            frame: Err((42, Status::ErrTooLarge)),
            consumed: exact_max.len(),
        }
    );

    // FRAME_REQ_MAX + 1 prefix alone is immediately Fatal without needing body.
    assert_eq!(
        parse_request(&(FRAME_REQ_MAX + 1).to_le_bytes()),
        Parsed::Fatal
    );
    assert_eq!(
        parse_request(&(FRAME_REQ_MIN - 1).to_le_bytes()),
        Parsed::Fatal
    );

    // Response boundary: FRAME_RESP_MIN + 65_536 ok, + 65_537 Fatal.
    let max_resp = ResponseFrame {
        status: Status::Ok,
        req_id: 7,
        payload: vec![0x22; 65_536],
    };
    let mut rbuf = Vec::new();
    encode_response(&max_resp, &mut rbuf);
    assert_eq!(
        parse_response(&rbuf),
        Parsed::Frame {
            frame: max_resp,
            consumed: rbuf.len()
        }
    );
    assert_eq!(
        parse_response(&(FRAME_RESP_MIN + 65_537).to_le_bytes()),
        Parsed::Fatal
    );
    assert_eq!(
        parse_response(&(FRAME_RESP_MIN - 1).to_le_bytes()),
        Parsed::Fatal
    );

    // Hello reserved non-zero rejected.
    let h = Hello {
        proto_ver: PROTO_VER,
        shard_id: 0,
        nshards: 1,
        hash_seed: 123,
        key_max: KEY_MAX as u16,
        val_max: VAL_MAX as u32,
    };
    let mut hb = Vec::new();
    h.encode(&mut hb);
    assert_eq!(Hello::decode(&hb), Some(h));
    hb[18] = 1;
    assert_eq!(Hello::decode(&hb), None);
}
