//! Records and segment headers (`docs/formats.md` sections 6 and 7): encode,
//! decode and check them, and walk the records of one segment image.
//!
//! Every multi-byte field is little-endian. The checks of `decode` and
//! `decode_seg_header` run in the order the T-2.1 contract gives, so the error
//! names the first rule a buffer breaks.

use emberkv_hash::{crc32c, Crc32c};

use crate::consts::{
    BLOCK, KEY_MAX, KEY_MIN, NONE_U32, REC_ALIGN, REC_HDR, SEG_HDR, SEG_SIZE, VAL_MAX,
};
use crate::types::{Addr, Class, Lsn, SegId, Stream};

// ---------------------------------------------------------------------------
// Record layout (`docs/formats.md` section 6)
// ---------------------------------------------------------------------------

const REC_CRC: usize = 0;
const REC_TOTAL_LEN: usize = 4;
const REC_LSN: usize = 8;
const REC_EXPIRE_AT: usize = 16;
const REC_KEY_LEN: usize = 20;
const REC_FLAGS: usize = 22;
const REC_VER: usize = 23;
const REC_VAL_LEN: usize = 24;
const REC_EPOCH: usize = 28;
/// `home` of a hot copy, right after the fixed header.
const REC_HOME: usize = REC_HDR as usize;
/// Size of the `home` field.
const HOME_LEN: u32 = 8;
/// The CRC covers the store id, then the record from here to the end of
/// `total_len`.
const REC_CRC_FROM: usize = REC_TOTAL_LEN;

/// Value of `ver` in every record.
const RECORD_VERSION: u8 = 1;
/// `flags` bit 0: the record belongs to the durable group.
const FLAG_DURABLE: u8 = 1 << 0;
/// `flags` bit 1: delete record.
const FLAG_TOMBSTONE: u8 = 1 << 1;
/// `flags` bit 2: hot copy, carries `home`.
const FLAG_HOT_COPY: u8 = 1 << 2;
/// Every `flags` bit with a meaning; the others must be 0.
const FLAGS_KNOWN: u8 = FLAG_DURABLE | FLAG_TOMBSTONE | FLAG_HOT_COPY;

/// Smallest valid record: the header and the shortest key, rounded up to
/// `REC_ALIGN`. Also the least room the segment walk needs to read a record.
const REC_MIN: u32 = (REC_HDR + KEY_MIN as u32).next_multiple_of(REC_ALIGN);
const REC_MIN_USIZE: usize = REC_MIN as usize;
/// What `encoded_len` returns when the true length does not fit in u32: the
/// largest multiple of `REC_ALIGN`, far above `SEG_SIZE`.
const ENCODED_LEN_SATURATED: u32 = u32::MAX - (REC_ALIGN - 1);

const _: () = assert!(REC_MIN == 40);
// Every fixed field, `home` included, lies in the first REC_MIN bytes.
const _: () = assert!(REC_HOME + HOME_LEN as usize <= REC_MIN_USIZE);
const _: () = assert!(REC_EPOCH + 4 == REC_HOME);
const _: () = assert!(KEY_MAX <= u16::MAX as usize);

/// A record decoded in place: `key` and `value` borrow the buffer.
/// `home` is `Some` for a hot copy; `total_len` includes header and padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordRef<'a> {
    pub lsn: Lsn,
    /// Epoch of the run that wrote the record.
    pub epoch: u32,
    pub expire_at: u32,
    pub class: Class,
    pub tombstone: bool,
    pub home: Option<Addr>,
    pub key: &'a [u8],
    pub value: &'a [u8],
    pub total_len: u32,
}

/// The fields of a record to encode. `home` is `Some` for a hot copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordSpec<'a> {
    pub lsn: Lsn,
    /// Epoch of the run writing the record.
    pub epoch: u32,
    pub expire_at: u32,
    pub class: Class,
    pub tombstone: bool,
    pub home: Option<Addr>,
    pub key: &'a [u8],
    pub value: &'a [u8],
}

/// The CRC of the records of one store: the state after the store id, computed
/// once, so that a record costs no more than its own bytes.
///
/// The store id never leaves the server, so bytes a client chose do not pass for
/// a record, wherever in a segment they lie (`docs/decisions.md` D-24).
#[derive(Debug, Clone)]
pub struct RecordCrc {
    after_id: Crc32c,
}

impl RecordCrc {
    /// `store_id` is the part of the store id that segment headers carry; a
    /// store with no file uses 0.
    pub fn new(store_id: u64) -> RecordCrc {
        let mut after_id = Crc32c::new();
        after_id.update(&store_id.to_le_bytes());
        RecordCrc { after_id }
    }

    /// `crc` of a record, given its bytes from `total_len` on.
    fn of(&self, body: &[u8]) -> u32 {
        let mut crc = self.after_id.clone();
        crc.update(body);
        crc.finish()
    }
}

/// Why a record, a segment header (or, from stage 3, a superblock) is not valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordError {
    /// The buffer ends before the structure does.
    TooShort,
    /// `total_len` is not a multiple of 8, below the minimum, or past the segment end.
    BadLength,
    /// `ver` is not 1.
    BadVersion,
    /// A reserved bit or byte is not 0.
    BadReserved,
    /// A field is outside its limits, or `total_len` does not match the formula.
    BadLimits,
    /// The CRC does not match.
    BadCrc,
    /// The magic bytes are wrong.
    BadMagic,
}

/// `total_len` of a record: `round_up_8(32 + (8 if hot copy) + key_len + val_len)`.
/// Lengths whose total does not fit in u32 give `u32::MAX - 7`, which no
/// segment can hold.
pub fn encoded_len(key_len: usize, val_len: usize, hot_copy: bool) -> u32 {
    let fixed = REC_HDR + if hot_copy { HOME_LEN } else { 0 };
    let key = u64::try_from(key_len).unwrap_or(u64::MAX);
    let val = u64::try_from(val_len).unwrap_or(u64::MAX);
    let raw = u64::from(fixed).saturating_add(key).saturating_add(val);
    raw.checked_next_multiple_of(u64::from(REC_ALIGN))
        .and_then(|len| u32::try_from(len).ok())
        .unwrap_or(ENCODED_LEN_SATURATED)
}

/// The `total_len` field of the record that starts at `bytes`, unchecked.
pub fn record_len(bytes: &[u8]) -> Option<u32> {
    let field = bytes.get(REC_TOTAL_LEN..REC_TOTAL_LEN + 4)?;
    Some(u32::from_le_bytes(field.try_into().ok()?))
}

/// Encode `spec` at the start of `out` as a record of the store of `crc`; return
/// `total_len`. Padding is zero and
/// bytes of `out` past `total_len` are left alone.
///
/// Programmer errors (panic): `out` shorter than `total_len`, a key length
/// outside `KEY_MIN..=KEY_MAX`, a value longer than `VAL_MAX`, a `home` of
/// `Addr::NONE`, and the field combinations `docs/formats.md` section 6 rules
/// out (a hot copy outside the durable class, a cache record with a non-zero
/// `lsn`, a delete record with a value). Callers check request limits before they get
/// here.
pub fn encode(spec: &RecordSpec, crc: &RecordCrc, out: &mut [u8]) -> u32 {
    let key_len = spec.key.len();
    let val_len = spec.value.len();
    assert!(
        (KEY_MIN..=KEY_MAX).contains(&key_len),
        "record key length {key_len} out of range"
    );
    assert!(
        val_len <= VAL_MAX,
        "record value length {val_len} out of range"
    );
    if let Some(home) = spec.home {
        assert!(!home.is_none(), "record is a hot copy with no home address");
    }
    assert!(
        spec.home.is_none() || spec.class == Class::Durable,
        "record is a hot copy outside the durable class"
    );
    assert!(
        spec.class == Class::Durable || spec.lsn == 0,
        "cache record with lsn {}",
        spec.lsn
    );
    assert!(
        !spec.tombstone || val_len == 0,
        "delete record with a value of {val_len} bytes"
    );
    let total_len = encoded_len(key_len, val_len, spec.home.is_some());
    let total = total_len as usize;
    assert!(
        out.len() >= total,
        "record of {total_len} bytes does not fit in {} bytes",
        out.len()
    );
    let rec = &mut out[..total];
    let mut flags = 0;
    if spec.class == Class::Durable {
        flags |= FLAG_DURABLE;
    }
    if spec.tombstone {
        flags |= FLAG_TOMBSTONE;
    }
    put_u32(rec, REC_TOTAL_LEN, total_len);
    put_u64(rec, REC_LSN, spec.lsn);
    put_u32(rec, REC_EXPIRE_AT, spec.expire_at);
    // Both lengths were checked against their limits above, so they fit.
    put_u16(rec, REC_KEY_LEN, key_len as u16);
    put_u32(rec, REC_VAL_LEN, val_len as u32);
    put_u32(rec, REC_EPOCH, spec.epoch);
    let mut pos = REC_HDR as usize;
    if let Some(home) = spec.home {
        flags |= FLAG_HOT_COPY;
        put_u64(rec, REC_HOME, home.raw());
        pos += HOME_LEN as usize;
    }
    rec[REC_FLAGS] = flags;
    rec[REC_VER] = RECORD_VERSION;
    // No sums here: the key and value areas come from splitting `rec`. The
    // splits stay in bounds because `rec` is `total_len` bytes and `total_len`
    // = round_up_8(pos + key_len + val_len), with pos <= 40, key_len <= KEY_MAX
    // and val_len <= VAL_MAX checked above.
    let (key_area, value_and_pad) = rec[pos..].split_at_mut(key_len);
    let (value_area, padding) = value_and_pad.split_at_mut(val_len);
    key_area.copy_from_slice(spec.key);
    value_area.copy_from_slice(spec.value);
    padding.fill(0);
    let crc = crc.of(&rec[REC_CRC_FROM..]);
    put_u32(rec, REC_CRC, crc);
    total_len
}

/// Decode and check the record at the start of `buf`. `max_len` is the number
/// of bytes from the start of the record to the end of its segment, `crc` the
/// one of the store: a record of another store is `BadCrc`.
///
/// Checks, in the order of the T-2.1 contract (`docs/formats.md` section 6):
///
/// 1. `buf` shorter than 40 bytes: `TooShort`;
/// 2. `total_len` not a multiple of 8, below 40 or above `max_len`: `BadLength`;
/// 3. `buf` shorter than `total_len`: `TooShort`;
/// 4. `ver` not 1: `BadVersion`;
/// 5. a reserved `flags` bit set: `BadReserved`;
/// 6. `key_len` or `val_len` out of limits, or `total_len` not matching the
///    formula: `BadLimits`;
/// 7. wrong CRC: `BadCrc`.
///
/// Checks the contract does not list run only after the CRC matched, so they
/// never hide a `BadCrc`, and return `BadLimits`:
///
/// 8. the `home` of a hot copy is not a valid non-zero address;
/// 9. a field combination section 6 rules out: a hot copy outside the durable
///    class, a cache record with a non-zero `lsn`, a delete record with a value.
pub fn decode<'a>(
    buf: &'a [u8],
    max_len: u32,
    crc: &RecordCrc,
) -> Result<RecordRef<'a>, RecordError> {
    let Some(hdr) = buf.first_chunk::<REC_MIN_USIZE>() else {
        return Err(RecordError::TooShort);
    };
    let total_len = u32_at(hdr, REC_TOTAL_LEN);
    if !total_len.is_multiple_of(REC_ALIGN) || total_len < REC_MIN || total_len > max_len {
        return Err(RecordError::BadLength);
    }
    let rec = usize::try_from(total_len)
        .ok()
        .and_then(|total| buf.get(..total))
        .ok_or(RecordError::TooShort)?;
    if hdr[REC_VER] != RECORD_VERSION {
        return Err(RecordError::BadVersion);
    }
    let flags = hdr[REC_FLAGS];
    if flags & !FLAGS_KNOWN != 0 {
        return Err(RecordError::BadReserved);
    }
    let hot = flags & FLAG_HOT_COPY != 0;
    let key_len = usize::from(u16_at(hdr, REC_KEY_LEN));
    let val_len = usize::try_from(u32_at(hdr, REC_VAL_LEN)).map_err(|_| RecordError::BadLimits)?;
    if !(KEY_MIN..=KEY_MAX).contains(&key_len)
        || val_len > VAL_MAX
        || encoded_len(key_len, val_len, hot) != total_len
    {
        return Err(RecordError::BadLimits);
    }
    if u32_at(hdr, REC_CRC) != crc.of(&rec[REC_CRC_FROM..]) {
        return Err(RecordError::BadCrc);
    }
    let home = if hot {
        match Addr::from_raw(u64_at(hdr, REC_HOME)) {
            Some(home) if !home.is_none() => Some(home),
            _ => return Err(RecordError::BadLimits),
        }
    } else {
        None
    };
    let lsn = u64_at(hdr, REC_LSN);
    let class = if flags & FLAG_DURABLE != 0 {
        Class::Durable
    } else {
        Class::Cache
    };
    let tombstone = flags & FLAG_TOMBSTONE != 0;
    if !combination_ok(class, lsn, tombstone, hot, val_len) {
        return Err(RecordError::BadLimits);
    }
    // total_len matches the formula, so key and value lie inside `rec`; the
    // checked sums and `get` only keep a broken bound from panicking.
    let key_at = REC_HDR as usize + if hot { HOME_LEN as usize } else { 0 };
    let val_at = key_at.checked_add(key_len).ok_or(RecordError::BadLength)?;
    let val_end = val_at.checked_add(val_len).ok_or(RecordError::BadLength)?;
    let key = rec.get(key_at..val_at).ok_or(RecordError::BadLength)?;
    let value = rec.get(val_at..val_end).ok_or(RecordError::BadLength)?;
    Ok(RecordRef {
        lsn,
        epoch: u32_at(hdr, REC_EPOCH),
        expire_at: u32_at(hdr, REC_EXPIRE_AT),
        class,
        tombstone,
        home,
        key,
        value,
        total_len,
    })
}

/// The field combinations `docs/formats.md` section 6 allows: a hot copy only
/// in the durable class (`flags` bit 2), a cache record only with `lsn` 0
/// (`lsn`), a delete record only with `val_len` 0 (`val_len`).
fn combination_ok(class: Class, lsn: Lsn, tombstone: bool, hot_copy: bool, val_len: usize) -> bool {
    let durable = class == Class::Durable;
    (!hot_copy || durable) && (durable || lsn == 0) && (!tombstone || val_len == 0)
}

/// Decode and check the framing and field limits of the record at the start of
/// `buf` without computing its CRC32C.
///
/// Used only on RAM-only segment images written by this shard to check index
/// liveness or discard overwritten cache records before verifying the CRC on
/// records that are live, copied, spilled, or returned to a client. Never used
/// to trust bytes read from SSD (`docs/formats.md` section 6).
pub fn decode_unchecked_crc<'a>(buf: &'a [u8], max_len: u32) -> Result<RecordRef<'a>, RecordError> {
    let Some(hdr) = buf.first_chunk::<REC_MIN_USIZE>() else {
        return Err(RecordError::TooShort);
    };
    let total_len = u32_at(hdr, REC_TOTAL_LEN);
    if !total_len.is_multiple_of(REC_ALIGN) || total_len < REC_MIN || total_len > max_len {
        return Err(RecordError::BadLength);
    }
    let rec = usize::try_from(total_len)
        .ok()
        .and_then(|total| buf.get(..total))
        .ok_or(RecordError::TooShort)?;
    if hdr[REC_VER] != RECORD_VERSION {
        return Err(RecordError::BadVersion);
    }
    let flags = hdr[REC_FLAGS];
    if flags & !FLAGS_KNOWN != 0 {
        return Err(RecordError::BadReserved);
    }
    let hot = flags & FLAG_HOT_COPY != 0;
    let key_len = usize::from(u16_at(hdr, REC_KEY_LEN));
    let val_len = usize::try_from(u32_at(hdr, REC_VAL_LEN)).map_err(|_| RecordError::BadLimits)?;
    if !(KEY_MIN..=KEY_MAX).contains(&key_len)
        || val_len > VAL_MAX
        || encoded_len(key_len, val_len, hot) != total_len
    {
        return Err(RecordError::BadLimits);
    }
    let home = if hot {
        match Addr::from_raw(u64_at(hdr, REC_HOME)) {
            Some(home) if !home.is_none() => Some(home),
            _ => return Err(RecordError::BadLimits),
        }
    } else {
        None
    };
    let lsn = u64_at(hdr, REC_LSN);
    let class = if flags & FLAG_DURABLE != 0 {
        Class::Durable
    } else {
        Class::Cache
    };
    let tombstone = flags & FLAG_TOMBSTONE != 0;
    if !combination_ok(class, lsn, tombstone, hot, val_len) {
        return Err(RecordError::BadLimits);
    }
    let key_at = REC_HDR as usize + if hot { HOME_LEN as usize } else { 0 };
    let val_at = key_at.checked_add(key_len).ok_or(RecordError::BadLength)?;
    let val_end = val_at.checked_add(val_len).ok_or(RecordError::BadLength)?;
    let key = rec.get(key_at..val_at).ok_or(RecordError::BadLength)?;
    let value = rec.get(val_at..val_end).ok_or(RecordError::BadLength)?;
    Ok(RecordRef {
        lsn,
        epoch: u32_at(hdr, REC_EPOCH),
        expire_at: u32_at(hdr, REC_EXPIRE_AT),
        class,
        tombstone,
        home,
        key,
        value,
        total_len,
    })
}

/// Verify the CRC32C of a record of `total_len` bytes at the start of `buf`
/// whose header was already parsed by [`decode_unchecked_crc`].
pub fn verify_record_crc(buf: &[u8], total_len: u32, crc: &RecordCrc) -> bool {
    let Some(hdr) = buf.first_chunk::<REC_MIN_USIZE>() else {
        return false;
    };
    let Some(rec) = usize::try_from(total_len)
        .ok()
        .and_then(|total| buf.get(..total))
    else {
        return false;
    };
    u32_at(hdr, REC_CRC) == crc.of(&rec[REC_CRC_FROM..])
}

/// Replace `home` of the hot copy at the start of `buf` and recompute its CRC.
///
/// The record must be a valid hot copy, checked first so that recomputing the
/// CRC never makes a corrupt record look valid. Anything else, or a `home` of
/// `Addr::NONE`, is a programmer error (panic): this only runs on RAM images
/// the shard wrote itself.
pub fn set_home(buf: &mut [u8], home: Addr, crc: &RecordCrc) {
    assert!(!home.is_none(), "set_home with no home address");
    let max_len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
    let total_len = match decode(buf, max_len, crc) {
        Ok(rec) if rec.home.is_some() => rec.total_len,
        Ok(_) => panic!("set_home on a record that is not a hot copy"),
        Err(err) => panic!("set_home on an invalid record: {err:?}"),
    };
    let rec = &mut buf[..total_len as usize];
    put_u64(rec, REC_HOME, home.raw());
    let crc = crc.of(&rec[REC_CRC_FROM..]);
    put_u32(rec, REC_CRC, crc);
}

// ---------------------------------------------------------------------------
// Segment header (`docs/formats.md` section 7.1)
// ---------------------------------------------------------------------------

const SH_MAGIC: usize = 0;
const SH_VER: usize = 4;
const SH_STREAM: usize = 6;
const SH_FLAGS: usize = 7;
const SH_SEG_ID: usize = 8;
const SH_CREATED_S: usize = 12;
const SH_SEG_SEQ: usize = 16;
const SH_FIRST_LSN: usize = 24;
const SH_NEXT_SEG: usize = 32;
const SH_EPOCH: usize = 36;
const SH_STORE_ID: usize = 40;
const SH_CHAIN_SEQ: usize = 48;
const SH_RESERVED: usize = 56;
const SH_CRC: usize = 60;
const SH_LEN: usize = SEG_HDR as usize;

/// Magic bytes of a segment header.
const SEG_MAGIC: [u8; 4] = *b"KSEG";
/// Value of `ver` in every segment header.
const SEG_VERSION: u16 = 1;

const _: () = assert!(SH_RESERVED + 4 == SH_CRC);
const _: () = assert!(SH_CRC + 4 == SH_LEN);

/// Segment header fields. `next_seg` is `None` when the on-disk value is `NONE_U32`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegHeader {
    pub stream: Stream,
    pub seg_id: SegId,
    pub created_s: u32,
    pub seg_seq: u64,
    pub first_lsn: Lsn,
    pub next_seg: Option<SegId>,
    pub epoch: u32,
    pub store_id: u64,
    pub chain_seq: u64,
}

/// Encode `h` into the first 64 bytes of `out`; later bytes are left alone.
/// `out` shorter than 64 bytes, or `next_seg` of `Some(SegId(NONE_U32))`, is a
/// programmer error (panic).
pub fn encode_seg_header(h: &SegHeader, out: &mut [u8]) {
    let next_seg = match h.next_seg {
        Some(seg) => {
            assert!(seg.0 != NONE_U32, "next_seg {} is the none marker", seg.0);
            seg.0
        }
        None => NONE_U32,
    };
    let Some(hdr) = out.first_chunk_mut::<SH_LEN>() else {
        panic!("segment header does not fit in {} bytes", out.len());
    };
    hdr.fill(0);
    hdr[SH_MAGIC..SH_MAGIC + SEG_MAGIC.len()].copy_from_slice(&SEG_MAGIC);
    put_u16(hdr, SH_VER, SEG_VERSION);
    hdr[SH_STREAM] = h.stream.code();
    put_u32(hdr, SH_SEG_ID, h.seg_id.0);
    put_u32(hdr, SH_CREATED_S, h.created_s);
    put_u64(hdr, SH_SEG_SEQ, h.seg_seq);
    put_u64(hdr, SH_FIRST_LSN, h.first_lsn);
    put_u32(hdr, SH_NEXT_SEG, next_seg);
    put_u32(hdr, SH_EPOCH, h.epoch);
    put_u64(hdr, SH_STORE_ID, h.store_id);
    put_u64(hdr, SH_CHAIN_SEQ, h.chain_seq);
    let crc = crc32c(&hdr[..SH_CRC]);
    put_u32(hdr, SH_CRC, crc);
}

/// Decode and check the segment header at the start of `buf`.
///
/// Checks, in order (`docs/formats.md` section 7.1): shorter than 64 bytes is
/// `TooShort`; wrong magic is `BadMagic`; `ver` not 1 is `BadVersion`; `flags`
/// or the reserved bytes not 0 is `BadReserved`; a stream code not in section
/// 7.2 is `BadLimits`; a wrong CRC is `BadCrc`.
pub fn decode_seg_header(buf: &[u8]) -> Result<SegHeader, RecordError> {
    let Some(hdr) = buf.first_chunk::<SH_LEN>() else {
        return Err(RecordError::TooShort);
    };
    if hdr[SH_MAGIC..SH_MAGIC + SEG_MAGIC.len()] != SEG_MAGIC {
        return Err(RecordError::BadMagic);
    }
    if u16_at(hdr, SH_VER) != SEG_VERSION {
        return Err(RecordError::BadVersion);
    }
    if hdr[SH_FLAGS] != 0 || u32_at(hdr, SH_RESERVED) != 0 {
        return Err(RecordError::BadReserved);
    }
    let stream = Stream::from_code(hdr[SH_STREAM]).ok_or(RecordError::BadLimits)?;
    if u32_at(hdr, SH_CRC) != crc32c(&hdr[..SH_CRC]) {
        return Err(RecordError::BadCrc);
    }
    let next_seg = u32_at(hdr, SH_NEXT_SEG);
    Ok(SegHeader {
        stream,
        seg_id: SegId(u32_at(hdr, SH_SEG_ID)),
        created_s: u32_at(hdr, SH_CREATED_S),
        seg_seq: u64_at(hdr, SH_SEG_SEQ),
        first_lsn: u64_at(hdr, SH_FIRST_LSN),
        next_seg: (next_seg != NONE_U32).then_some(SegId(next_seg)),
        epoch: u32_at(hdr, SH_EPOCH),
        store_id: u64_at(hdr, SH_STORE_ID),
        chain_seq: u64_at(hdr, SH_CHAIN_SEQ),
    })
}

// ---------------------------------------------------------------------------
// Segment walk (`docs/formats.md` section 7.4)
// ---------------------------------------------------------------------------

/// How a segment walk ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkStop {
    /// No more records in the segment.
    End,
    /// The callback asked to stop. `offset` is where the next unvisited record
    /// starts (zero runs already skipped by the section 7.4 rule), or the end
    /// of the segment when no record follows; resume the walk there.
    Stopped { offset: u32 },
    /// The record at `offset` is not valid.
    Invalid { offset: u32, err: RecordError },
}

/// Walk the records of the segment image `seg` (byte 0 of `seg` is byte 0 of
/// the segment) from offset `from`, by the rule of `docs/formats.md` section
/// 7.4. `f` gets each record and its offset and returns `true` to go on,
/// `false` to stop. `crc` is the one of the store.
///
/// The segment ends at `SEG_SIZE`, or at the end of `seg` if that is shorter;
/// bytes of `seg` past `SEG_SIZE` are never read. `from` is `SEG_HDR` or an
/// offset from `WalkStop::Stopped`; it must be a multiple of `REC_ALIGN` and
/// at least `SEG_HDR`.
pub fn walk_segment<'a>(
    seg: &'a [u8],
    from: u32,
    crc: &RecordCrc,
    mut f: impl FnMut(u32, RecordRef<'a>) -> bool,
) -> WalkStop {
    debug_assert!(
        from >= SEG_HDR && from.is_multiple_of(REC_ALIGN),
        "walk_segment from offset {from}"
    );
    let end = u32::try_from(seg.len()).unwrap_or(u32::MAX).min(SEG_SIZE);
    let mut offset = from;
    loop {
        // Steps 1 and 2.
        let Some((at, rest)) = next_record(seg, end, offset) else {
            return WalkStop::End;
        };
        // Steps 3 and 4. `rest` runs from `at` to the segment end.
        let rec = match decode(rest, end - at, crc) {
            Ok(rec) => rec,
            Err(err) => return WalkStop::Invalid { offset: at, err },
        };
        // decode checked total_len <= end - at, so this cannot overflow.
        let next = at.saturating_add(rec.total_len);
        if !f(at, rec) {
            let resume = match next_record(seg, end, next) {
                Some((resume, _)) => resume,
                // No record follows: the segment end, kept a multiple of
                // REC_ALIGN so it is a valid `from`. A walk from it ends at once.
                None => end - end % REC_ALIGN,
            };
            return WalkStop::Stopped { offset: resume };
        }
        offset = next;
    }
}

/// Offset of the next record from `offset` within `seg[..end]`, skipping zero
/// `total_len` padding blocks per `docs/formats.md` section 7.4 steps 1 and 2.
pub(crate) fn next_record_offset(seg: &[u8], end: u32, offset: u32) -> Option<u32> {
    next_record(seg, end, offset).map(|(at, _)| at)
}

/// Steps 1 and 2 of `docs/formats.md` section 7.4 from `offset`: skip zero
/// `total_len` to the next block until a non-zero `total_len` is found. Returns
/// its offset and the bytes from there to `end`, or `None` when the segment
/// has no room for another record. `end <= seg.len()`.
fn next_record(seg: &[u8], end: u32, mut offset: u32) -> Option<(u32, &[u8])> {
    loop {
        // Step 1: no room left for a record.
        let room_end = offset.checked_add(REC_MIN).filter(|&e| e <= end)?;
        // offset + REC_MIN <= end <= seg.len(), so both slices exist.
        let rest = seg.get(offset as usize..end as usize)?;
        let hdr = seg
            .get(offset as usize..room_end as usize)?
            .first_chunk::<REC_MIN_USIZE>()?;
        // Step 2: zero total_len means no more records in this block.
        if u32_at(hdr, REC_TOTAL_LEN) != 0 {
            return Some((offset, rest));
        }
        offset = (offset / BLOCK).checked_add(1)?.checked_mul(BLOCK)?;
    }
}

// ---------------------------------------------------------------------------
// Little-endian field access. Callers pass in-bounds positions: every field is
// read from a fixed-size header array or written into a buffer already sized
// to hold it.
// ---------------------------------------------------------------------------

fn u16_at(b: &[u8], at: usize) -> u16 {
    let mut le = [0; 2];
    le.copy_from_slice(&b[at..at + 2]);
    u16::from_le_bytes(le)
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    let mut le = [0; 4];
    le.copy_from_slice(&b[at..at + 4]);
    u32::from_le_bytes(le)
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut le = [0; 8];
    le.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(le)
}

fn put_u16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_u64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::{BLOCK, KEY_MAX, NONE_U32, RAM_SEG_BASE, SEG_HDR, SEG_SIZE, VAL_MAX};
    use emberkv_hash::crc32c;

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    /// The store id of every record in these tests but where one says otherwise.
    const STORE_ID: u64 = 0xCAFE_BABE_1234_5678;

    fn store_crc() -> RecordCrc {
        RecordCrc::new(STORE_ID)
    }

    // The functions under test, for the store `STORE_ID`.

    fn encode(spec: &RecordSpec, out: &mut [u8]) -> u32 {
        super::encode(spec, &store_crc(), out)
    }

    fn decode(buf: &[u8], max_len: u32) -> Result<RecordRef<'_>, RecordError> {
        super::decode(buf, max_len, &store_crc())
    }

    fn set_home(buf: &mut [u8], home: Addr) {
        super::set_home(buf, home, &store_crc());
    }

    fn walk_segment<'a>(
        seg: &'a [u8],
        from: u32,
        f: impl FnMut(u32, RecordRef<'a>) -> bool,
    ) -> WalkStop {
        super::walk_segment(seg, from, &store_crc(), f)
    }

    /// `crc` of the record at the start of `rec`, by the words of
    /// `docs/formats.md` section 6.
    fn crc_of(rec: &[u8]) -> u32 {
        let total = u32::from_le_bytes(rec[4..8].try_into().unwrap()) as usize;
        crc32c(&[&STORE_ID.to_le_bytes(), &rec[4..total]].concat())
    }

    /// Deterministic generator for the fuzz tests (splitmix64).
    struct TestRng(u64);

    impl TestRng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                *b = self.next() as u8;
            }
        }
    }

    fn addr(seg: u32, offset: u32) -> Addr {
        Addr::new(SegId(seg), offset).expect("valid address")
    }

    /// A hot copy (durable, lsn set) when `home` is given, else a cache record (lsn 0).
    fn spec<'a>(key: &'a [u8], value: &'a [u8], home: Option<Addr>) -> RecordSpec<'a> {
        let (class, lsn) = match home {
            Some(_) => (Class::Durable, 0x0A0B_0C0D_0E0F_1011),
            None => (Class::Cache, 0),
        };
        RecordSpec {
            lsn,
            epoch: 0x8000_0003,
            expire_at: 0xFEDC_BA98,
            class,
            tombstone: false,
            home,
            key,
            value,
        }
    }

    fn encode_vec(spec: &RecordSpec) -> Vec<u8> {
        let mut out =
            vec![0u8; encoded_len(spec.key.len(), spec.value.len(), spec.home.is_some()) as usize];
        let n = encode(spec, &mut out);
        assert_eq!(n as usize, out.len());
        out
    }

    fn assert_matches_spec(r: &RecordRef, s: &RecordSpec) {
        assert_eq!(r.lsn, s.lsn);
        assert_eq!(r.epoch, s.epoch);
        assert_eq!(r.expire_at, s.expire_at);
        assert_eq!(r.class, s.class);
        assert_eq!(r.tombstone, s.tombstone);
        assert_eq!(r.home, s.home);
        assert_eq!(r.key, s.key);
        assert_eq!(r.value, s.value);
    }

    /// Recompute the record CRC in place after a test edits a field.
    fn fix_record_crc(rec: &mut [u8]) {
        let crc = crc_of(rec);
        rec[0..4].copy_from_slice(&crc.to_le_bytes());
    }

    /// Recompute the segment header CRC in place after a test edits a field.
    fn fix_header_crc(hdr: &mut [u8]) {
        let crc = crc32c(&hdr[0..60]);
        hdr[60..64].copy_from_slice(&crc.to_le_bytes());
    }

    fn sample_header() -> SegHeader {
        SegHeader {
            stream: Stream::D0,
            seg_id: SegId(258),
            created_s: 0x6553_F100,
            seg_seq: 0x1122_3344_5566_7788,
            first_lsn: 0x100,
            next_seg: Some(SegId(259)),
            epoch: 3,
            store_id: 0xCAFE_BABE_1234_5678,
            chain_seq: 42,
        }
    }

    // -----------------------------------------------------------------------
    // encoded_len
    // -----------------------------------------------------------------------

    #[test]
    fn encoded_len_follows_the_formula() {
        assert_eq!(encoded_len(1, 0, false), 40);
        assert_eq!(encoded_len(1, 0, true), 48);
        assert_eq!(encoded_len(3, 5, true), 48);
        assert_eq!(encoded_len(3, 5, false), 40);
        assert_eq!(encoded_len(8, 0, false), 40);
        assert_eq!(encoded_len(9, 0, false), 48);
        assert_eq!(encoded_len(255, 8192, true), 8488);
        assert_eq!(encoded_len(255, 8192, false), 8480);
        for k in 1..=40usize {
            for v in 0..=17usize {
                for hot in [false, true] {
                    let raw = 32 + if hot { 8 } else { 0 } + k + v;
                    let want = raw.div_ceil(8) * 8;
                    assert_eq!(
                        encoded_len(k, v, hot) as usize,
                        want,
                        "k={k} v={v} hot={hot}"
                    );
                }
            }
        }
    }

    #[test]
    fn encoded_len_saturates_instead_of_overflowing() {
        let top = u32::MAX - 7;
        assert_eq!(encoded_len(usize::MAX, usize::MAX, true), top);
        assert_eq!(encoded_len(usize::MAX, 0, false), top);
        assert_eq!(encoded_len(u32::MAX as usize, 0, false), top);
        assert_eq!(top % 8, 0);
    }

    // -----------------------------------------------------------------------
    // Acceptance 1: encode then decode gives every field back.
    // -----------------------------------------------------------------------

    #[test]
    fn record_roundtrips_every_field() {
        let key_max = vec![0x5Au8; KEY_MAX];
        let val_max: Vec<u8> = (0..VAL_MAX).map(|i| (i * 7 + 3) as u8).collect();
        let keys: [&[u8]; 2] = [b"k", &key_max];
        let values: [&[u8]; 2] = [b"", &val_max];
        let homes = [
            None,
            Some(addr(17, 4096)),
            Some(addr(RAM_SEG_BASE + 9, SEG_SIZE - 8)),
        ];
        let mut cases = 0;
        for key in keys {
            for value in values {
                for home in homes {
                    for class in [Class::Cache, Class::Durable] {
                        for tombstone in [false, true] {
                            for (lsn, epoch, expire_at) in [
                                (0, 0, 0),
                                (1, 1, 1),
                                (u64::MAX, u32::MAX, u32::MAX),
                                (0x1234_5678_9ABC, 77, 1_700_000_000),
                            ] {
                                // Only the combinations formats.md section 6 allows:
                                // hot copies are durable, cache records carry lsn 0,
                                // delete records have no value.
                                let cache = class == Class::Cache;
                                if (cache && home.is_some()) || (tombstone && !value.is_empty()) {
                                    continue;
                                }
                                let lsn = if cache { 0 } else { lsn };
                                let s = RecordSpec {
                                    lsn,
                                    epoch,
                                    expire_at,
                                    class,
                                    tombstone,
                                    home,
                                    key,
                                    value,
                                };
                                let mut out = vec![0xAAu8; 9000];
                                let total = encode(&s, &mut out);
                                let raw = 32
                                    + if home.is_some() { 8 } else { 0 }
                                    + key.len()
                                    + value.len();
                                assert_eq!(total as usize, raw.div_ceil(8) * 8);
                                assert_eq!(
                                    total,
                                    encoded_len(key.len(), value.len(), home.is_some())
                                );
                                // Padding is zero; bytes past the record are untouched.
                                assert!(out[raw..total as usize].iter().all(|&b| b == 0));
                                assert!(out[total as usize..].iter().all(|&b| b == 0xAA));
                                let r = decode(&out, SEG_SIZE).expect("valid record");
                                assert_matches_spec(&r, &s);
                                assert_eq!(r.total_len, total);
                                // max_len exactly total_len is enough.
                                let r2 =
                                    decode(&out[..total as usize], total).expect("valid record");
                                assert_eq!(r2, r);
                                cases += 1;
                            }
                        }
                    }
                }
            }
        }
        // Cache: 2 keys x 3 (value, tombstone) pairs x 4 field sets, no home.
        // Durable: the same x 3 homes.
        assert_eq!(cases, 2 * 3 * 4 + 2 * 3 * 4 * 3);
    }

    // -----------------------------------------------------------------------
    // Acceptance 2: hand-written byte patterns lock the format. The records are
    // of the store `STORE_ID`, like `GOLDEN_HEADER`.
    // -----------------------------------------------------------------------

    /// Durable hot copy: lsn 0x0102030405060708, expire_at 0x11223344, epoch 7,
    /// home = segment 5 offset 4096 (raw 0xA0200), key "abc", value "hello".
    /// 32 + 8 + 3 + 5 = 48 bytes, no padding.
    const GOLDEN_HOT: [u8; 48] = [
        0x69, 0x9E, 0x94, 0x66, 0x30, 0x00, 0x00, 0x00, // crc, total_len
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // lsn
        0x44, 0x33, 0x22, 0x11, 0x03, 0x00, 0x05, 0x01, // expire_at, key_len, flags, ver
        0x05, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, // val_len, epoch
        0x00, 0x02, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, // home
        0x61, 0x62, 0x63, 0x68, 0x65, 0x6C, 0x6C, 0x6F, // "abc" "hello"
    ];

    /// Cache record: lsn 0, expire_at 0x5F5E1000, epoch 0xDEADBEEF, key "k",
    /// value "v1". 32 + 1 + 2 = 35 bytes, padded to 40.
    const GOLDEN_CACHE: [u8; 40] = [
        0x76, 0x6A, 0xA1, 0xEA, 0x28, 0x00, 0x00, 0x00, // crc, total_len
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // lsn
        0x00, 0x10, 0x5E, 0x5F, 0x01, 0x00, 0x00, 0x01, // expire_at, key_len, flags, ver
        0x02, 0x00, 0x00, 0x00, 0xEF, 0xBE, 0xAD, 0xDE, // val_len, epoch
        0x6B, 0x76, 0x31, 0x00, 0x00, 0x00, 0x00, 0x00, // "k" "v1", padding
    ];

    /// Durable delete record: lsn 9, no expiry, epoch 2, key "key", no value.
    const GOLDEN_TOMBSTONE: [u8; 40] = [
        0x14, 0xF1, 0x1F, 0xB9, 0x28, 0x00, 0x00, 0x00, // crc, total_len
        0x09, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // lsn
        0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x03, 0x01, // expire_at, key_len, flags, ver
        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, // val_len, epoch
        0x6B, 0x65, 0x79, 0x00, 0x00, 0x00, 0x00, 0x00, // "key", padding
    ];

    /// D0 segment header: seg_id 258, created_s 0x6553F100, seg_seq
    /// 0x1122334455667788, first_lsn 0x100, next_seg 259, epoch 3, store_id
    /// 0xCAFEBABE12345678, chain_seq 42.
    const GOLDEN_HEADER: [u8; 64] = [
        0x4B, 0x53, 0x45, 0x47, 0x01, 0x00, 0x00, 0x00, // "KSEG", ver, stream, flags
        0x02, 0x01, 0x00, 0x00, 0x00, 0xF1, 0x53, 0x65, // seg_id, created_s
        0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, // seg_seq
        0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // first_lsn
        0x03, 0x01, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, // next_seg, epoch
        0x78, 0x56, 0x34, 0x12, 0xBE, 0xBA, 0xFE, 0xCA, // store_id
        0x2A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // chain_seq
        0x00, 0x00, 0x00, 0x00, 0x2C, 0x78, 0xCC, 0x8E, // reserved, crc
    ];

    /// RAM_NEW segment header with no next segment: seg_id RAM_SEG_BASE + 7,
    /// created_s 1000, seg_seq 5, store_id 0x0102030405060708, rest 0.
    const GOLDEN_HEADER_RAM: [u8; 64] = [
        0x4B, 0x53, 0x45, 0x47, 0x01, 0x00, 0x20, 0x00, // "KSEG", ver, stream 32, flags
        0x07, 0x00, 0x40, 0x00, 0xE8, 0x03, 0x00, 0x00, // seg_id, created_s
        0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // seg_seq
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // first_lsn
        0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, // next_seg = NONE_U32, epoch
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // store_id
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // chain_seq
        0x00, 0x00, 0x00, 0x00, 0x21, 0xD4, 0xA4, 0xA1, // reserved, crc
    ];

    fn golden_hot_spec() -> RecordSpec<'static> {
        RecordSpec {
            lsn: 0x0102_0304_0506_0708,
            epoch: 7,
            expire_at: 0x1122_3344,
            class: Class::Durable,
            tombstone: false,
            home: Some(addr(5, 4096)),
            key: b"abc",
            value: b"hello",
        }
    }

    fn golden_cache_spec() -> RecordSpec<'static> {
        RecordSpec {
            lsn: 0,
            epoch: 0xDEAD_BEEF,
            expire_at: 0x5F5E_1000,
            class: Class::Cache,
            tombstone: false,
            home: None,
            key: b"k",
            value: b"v1",
        }
    }

    fn golden_tombstone_spec() -> RecordSpec<'static> {
        RecordSpec {
            lsn: 9,
            epoch: 2,
            expire_at: 0,
            class: Class::Durable,
            tombstone: true,
            home: None,
            key: b"key",
            value: b"",
        }
    }

    #[test]
    fn golden_records_decode_and_encode_byte_for_byte() {
        let cases: [(&[u8], RecordSpec); 3] = [
            (&GOLDEN_HOT, golden_hot_spec()),
            (&GOLDEN_CACHE, golden_cache_spec()),
            (&GOLDEN_TOMBSTONE, golden_tombstone_spec()),
        ];
        for (bytes, s) in cases {
            let r = decode(bytes, SEG_SIZE).expect("golden record is valid");
            assert_matches_spec(&r, &s);
            assert_eq!(r.total_len as usize, bytes.len());
            assert_eq!(encode_vec(&s), bytes);
        }
        assert_eq!(golden_hot_spec().home.map(Addr::raw), Some(0xA0200));
    }

    // D-24: a record is valid in its own store only.
    #[test]
    fn a_record_of_another_store_is_bad_crc() {
        for rec in [&GOLDEN_HOT[..], &GOLDEN_CACHE, &GOLDEN_TOMBSTONE] {
            for id in [0, STORE_ID + 1, STORE_ID ^ (1 << 63), STORE_ID.swap_bytes()] {
                let got = super::decode(rec, SEG_SIZE, &RecordCrc::new(id));
                assert_eq!(got, Err(RecordError::BadCrc), "{id:#x}");
            }
            // As before D-24: the CRC of the record alone.
            let mut plain = rec.to_vec();
            let crc = crc32c(&plain[4..]);
            plain[..4].copy_from_slice(&crc.to_le_bytes());
            assert_eq!(decode(&plain, SEG_SIZE), Err(RecordError::BadCrc));
        }
    }

    #[test]
    fn golden_headers_decode_and_encode_byte_for_byte() {
        let ram = SegHeader {
            stream: Stream::RamNew,
            seg_id: SegId(RAM_SEG_BASE + 7),
            created_s: 1000,
            seg_seq: 5,
            first_lsn: 0,
            next_seg: None,
            epoch: 0,
            store_id: 0x0102_0304_0506_0708,
            chain_seq: 0,
        };
        for (bytes, h) in [(GOLDEN_HEADER, sample_header()), (GOLDEN_HEADER_RAM, ram)] {
            assert_eq!(decode_seg_header(&bytes), Ok(h));
            let mut out = [0xAAu8; 64];
            encode_seg_header(&h, &mut out);
            assert_eq!(out, bytes);
        }
        assert_eq!(
            u32::from_le_bytes(GOLDEN_HEADER_RAM[32..36].try_into().unwrap()),
            NONE_U32
        );
    }

    // -----------------------------------------------------------------------
    // Acceptance 3: flipping any single bit never yields a different Ok.
    // -----------------------------------------------------------------------

    #[test]
    fn record_single_bit_flips_are_all_caught() {
        let key = vec![0x33u8; 200];
        let value: Vec<u8> = (0..700u32).map(|i| (i % 251) as u8).collect();
        let records = [
            GOLDEN_HOT.to_vec(),
            GOLDEN_CACHE.to_vec(),
            GOLDEN_TOMBSTONE.to_vec(),
            encode_vec(&spec(&key, &value, Some(addr(RAM_SEG_BASE + 1, 64)))),
            encode_vec(&spec(b"pad-me", b"x", None)),
        ];
        const TRAILER: usize = 16;
        let mut flips = 0;
        for rec in &records {
            let orig = decode(rec, SEG_SIZE).expect("valid record");
            let mut buf = rec.clone();
            buf.extend_from_slice(&[0x5Cu8; TRAILER]);
            let max_len = buf.len() as u32;
            for bit in 0..buf.len() * 8 {
                let mut flipped = buf.clone();
                flipped[bit / 8] ^= 1 << (bit % 8);
                let got = decode(&flipped, max_len);
                if bit / 8 < rec.len() {
                    assert!(got.is_err(), "flip of bit {bit} accepted: {got:?}");
                } else {
                    // A bit past the record is not part of it.
                    assert_eq!(got, Ok(orig), "flip of trailing bit {bit}");
                }
                flips += 1;
            }
        }
        assert!(flips > 8 * 900);
    }

    // -----------------------------------------------------------------------
    // Acceptance 4: decode never panics on random input.
    // -----------------------------------------------------------------------

    /// Check that an `Ok` from `decode` is consistent with the bytes it came
    /// from: re-encoding the decoded fields gives the same bytes, except the
    /// CRC and the padding. formats.md section 6 does not make zero padding a
    /// validity rule; the CRC covers it, so random padding with a fixed CRC
    /// is accepted.
    fn check_ok_is_canonical(buf: &[u8], max_len: u32, r: &RecordRef) {
        assert!(r.total_len <= max_len);
        let total = r.total_len as usize;
        assert!(total <= buf.len());
        assert_eq!(
            u32::from_le_bytes(buf[0..4].try_into().unwrap()),
            crc_of(buf)
        );
        let unpadded = 32 + if r.home.is_some() { 8 } else { 0 } + r.key.len() + r.value.len();
        assert!(unpadded <= total && total - unpadded < 8);
        let s = RecordSpec {
            lsn: r.lsn,
            epoch: r.epoch,
            expire_at: r.expire_at,
            class: r.class,
            tombstone: r.tombstone,
            home: r.home,
            key: r.key,
            value: r.value,
        };
        let again = encode_vec(&s);
        assert_eq!(again.len(), total);
        assert_eq!(again[4..unpadded], buf[4..unpadded]);
    }

    #[test]
    fn decode_survives_random_buffers() {
        let mut rng = TestRng(0x2_1000);
        let mut oks = 0;
        let mut errs = [0u32; 7];
        for i in 0..100_000u32 {
            let len = if i % 64 == 0 {
                rng.below(9000)
            } else {
                rng.below(400)
            } as usize;
            let mut buf = vec![0u8; len];
            rng.fill(&mut buf);
            // Three in four buffers get a plausible header so the later checks run.
            if len >= 40 && i % 4 != 0 {
                let total = (40 + rng.below((len - 40) as u64 + 1) as u32) & !7;
                buf[4..8].copy_from_slice(&total.to_le_bytes());
                buf[23] = if rng.below(16) == 0 {
                    rng.next() as u8
                } else {
                    1
                };
                buf[22] = if rng.below(16) == 0 {
                    rng.next() as u8
                } else {
                    rng.next() as u8 & 7
                };
                // Seven in eight follow the section 6 combinations: a cache
                // record has lsn 0 and no hot-copy bit, a delete record no value.
                let legal = rng.below(8) != 0;
                if legal && buf[22] & 1 == 0 {
                    buf[22] &= !4;
                    buf[8..16].fill(0);
                }
                let hot = buf[22] & 4 != 0;
                let tombstone = buf[22] & 2 != 0;
                let room = total as u64 - 32 - if hot { 8 } else { 0 };
                let (key_len, val_len) = if legal && tombstone {
                    (room.saturating_sub(rng.below(8)).max(1), 0)
                } else {
                    let key_len = 1 + rng.below(room.clamp(1, 300));
                    let val_len = room.saturating_sub(key_len).saturating_sub(rng.below(9));
                    (key_len, val_len)
                };
                buf[20..22].copy_from_slice(&(key_len as u16).to_le_bytes());
                buf[24..28].copy_from_slice(&(val_len as u32).to_le_bytes());
                if hot && rng.below(2) == 0 {
                    let home = addr(rng.below(1 << 23) as u32, 64 + 8 * rng.below(100) as u32);
                    buf[32..40].copy_from_slice(&home.raw().to_le_bytes());
                }
                if rng.below(2) == 0 && total as usize <= len {
                    fix_record_crc(&mut buf);
                }
            }
            let max_len = match rng.below(4) {
                0 => len as u32,
                1 => u32::MAX,
                2 => rng.next() as u32,
                _ => (len as u32).saturating_sub(8 * rng.below(3) as u32),
            };
            match decode(&buf, max_len) {
                Ok(r) => {
                    check_ok_is_canonical(&buf, max_len, &r);
                    oks += 1;
                }
                Err(e) => errs[e as usize] += 1,
            }
        }
        // The fuzz reached every check of decode (BadMagic is header-only).
        assert!(oks > 1000, "only {oks} valid records");
        for (code, &n) in errs.iter().enumerate().take(6) {
            assert!(n > 100, "error code {code} reached {n} times");
        }
    }

    #[test]
    fn walk_survives_random_segments() {
        let mut rng = TestRng(0x2_1001);
        let records = [
            GOLDEN_HOT.to_vec(),
            GOLDEN_CACHE.to_vec(),
            GOLDEN_TOMBSTONE.to_vec(),
        ];
        for _ in 0..300 {
            let len = 64 + rng.below(4 * BLOCK as u64) as usize;
            let mut seg = vec![0u8; len];
            let mut off = 64usize;
            while off + 48 <= len {
                match rng.below(8) {
                    0 => {
                        let n = (rng.below(48) as usize).min(len - off);
                        rng.fill(&mut seg[off..off + n]);
                        off += n;
                    }
                    1 => off += 8 * rng.below(64) as usize,
                    _ => {
                        let r = &records[rng.below(3) as usize];
                        seg[off..off + r.len()].copy_from_slice(r);
                        off += r.len();
                    }
                }
            }
            let from = 64 + 8 * rng.below(len as u64 / 8) as u32;
            let mut last = 0u32;
            let stop = walk_segment(&seg, from, |o, r| {
                assert!(o >= from && (o == from || o > last));
                assert!(o as usize + r.total_len as usize <= len);
                last = o;
                true
            });
            match stop {
                WalkStop::End => {}
                WalkStop::Invalid { offset, .. } => {
                    assert!(offset >= from && offset as usize + 40 <= len)
                }
                WalkStop::Stopped { .. } => panic!("f never asked to stop"),
            }
        }
    }

    // -----------------------------------------------------------------------
    // decode: each check and its order (formats.md section 6, stage-2 T-2.1)
    // -----------------------------------------------------------------------

    fn valid_record() -> Vec<u8> {
        GOLDEN_HOT.to_vec()
    }

    #[test]
    fn decode_too_short_comes_first() {
        let rec = valid_record();
        for n in 0..40 {
            assert_eq!(
                decode(&rec[..n], SEG_SIZE),
                Err(RecordError::TooShort),
                "len {n}"
            );
        }
        // Shorter than 40 wins even when total_len is also bad.
        let mut bad = rec.clone();
        bad[4..8].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(decode(&bad[..39], SEG_SIZE), Err(RecordError::TooShort));
        // Shorter than total_len wins over a bad version: total_len 48, ver 2,
        // 40-byte slice, max_len 48.
        let mut bad_ver = rec.clone();
        assert_eq!(u32::from_le_bytes(bad_ver[4..8].try_into().unwrap()), 48);
        bad_ver[23] = 2;
        assert_eq!(decode(&bad_ver[..40], 48), Err(RecordError::TooShort));
        assert_eq!(decode(&bad_ver, 48), Err(RecordError::BadVersion));
        // At least 40 bytes but shorter than total_len (48).
        for n in 40..48 {
            assert_eq!(
                decode(&rec[..n], SEG_SIZE),
                Err(RecordError::TooShort),
                "len {n}"
            );
        }
    }

    #[test]
    fn decode_bad_length() {
        let rec = valid_record();
        for total in [0u32, 8, 32, 33, 39, 41, 44, 47, 49, 52, 55, u32::MAX] {
            let mut bad = rec.clone();
            bad[4..8].copy_from_slice(&total.to_le_bytes());
            assert_eq!(
                decode(&bad, SEG_SIZE),
                Err(RecordError::BadLength),
                "total_len {total}"
            );
        }
        // Past max_len wins over a short buffer.
        assert_eq!(decode(&rec[..40], 40), Err(RecordError::BadLength));
    }

    // Acceptance 7.
    #[test]
    fn decode_max_len_below_total_len_is_bad_length() {
        let rec = valid_record();
        let total = rec.len() as u32;
        assert!(decode(&rec, total).is_ok());
        for max_len in [0, 1, 39, 40, total - 8, total - 1] {
            assert_eq!(
                decode(&rec, max_len),
                Err(RecordError::BadLength),
                "max_len {max_len}"
            );
        }
        let big = encode_vec(&spec(&[1u8; 255], &[2u8; 8192], Some(addr(1, 64))));
        let big_total = big.len() as u32;
        assert_eq!(decode(&big, big_total - 8), Err(RecordError::BadLength));
        assert!(decode(&big, big_total).is_ok());
    }

    #[test]
    fn decode_bad_version() {
        for ver in [0u8, 2, 0x81, 0xFF] {
            let mut bad = valid_record();
            bad[23] = ver;
            fix_record_crc(&mut bad);
            assert_eq!(
                decode(&bad, SEG_SIZE),
                Err(RecordError::BadVersion),
                "ver {ver}"
            );
            // Version is checked before the CRC.
            bad[0] ^= 1;
            assert_eq!(decode(&bad, SEG_SIZE), Err(RecordError::BadVersion));
        }
    }

    #[test]
    fn decode_bad_reserved_flags() {
        for bit in 3..8 {
            let mut bad = valid_record();
            bad[22] |= 1 << bit;
            fix_record_crc(&mut bad);
            assert_eq!(
                decode(&bad, SEG_SIZE),
                Err(RecordError::BadReserved),
                "flag bit {bit}"
            );
            // Reserved bits are checked before limits and CRC.
            bad[20] = 0;
            bad[0] ^= 1;
            assert_eq!(decode(&bad, SEG_SIZE), Err(RecordError::BadReserved));
        }
    }

    #[test]
    fn decode_bad_version_comes_before_bad_reserved() {
        let mut bad = valid_record();
        bad[23] = 2;
        bad[22] |= 1 << 7;
        fix_record_crc(&mut bad);
        assert_eq!(decode(&bad, SEG_SIZE), Err(RecordError::BadVersion));
    }

    #[test]
    fn decode_bad_limits() {
        // key_len out of range, with total_len and CRC adjusted so only the limit fails.
        let mut no_key = GOLDEN_CACHE.to_vec();
        no_key[20..22].copy_from_slice(&0u16.to_le_bytes());
        no_key[24..28].copy_from_slice(&3u32.to_le_bytes());
        fix_record_crc(&mut no_key);
        assert_eq!(decode(&no_key, SEG_SIZE), Err(RecordError::BadLimits));

        let long_key = encode_vec(&spec(&[7u8; 255], b"", None));
        let mut bad = long_key.clone();
        bad[20..22].copy_from_slice(&256u16.to_le_bytes());
        bad[24..28].copy_from_slice(&0u32.to_le_bytes());
        // 32 + 256 = 288 = total_len of key 255 rounded up, so the formula still holds.
        assert_eq!(long_key.len(), 288);
        fix_record_crc(&mut bad);
        assert_eq!(decode(&bad, SEG_SIZE), Err(RecordError::BadLimits));

        // val_len past VAL_MAX with a matching total_len.
        let mut big = vec![0u8; 8488];
        let n = encode(
            &spec(&[1u8; 255], &[2u8; 8192], Some(addr(1, 64))),
            &mut big,
        );
        assert_eq!(n, 8488);
        big[20..22].copy_from_slice(&254u16.to_le_bytes());
        big[24..28].copy_from_slice(&8193u32.to_le_bytes());
        fix_record_crc(&mut big);
        assert_eq!(decode(&big, SEG_SIZE), Err(RecordError::BadLimits));
        big[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
        fix_record_crc(&mut big);
        assert_eq!(decode(&big, SEG_SIZE), Err(RecordError::BadLimits));

        // total_len 8 more than the formula.
        let mut longer = GOLDEN_HOT.to_vec();
        longer.extend_from_slice(&[0u8; 8]);
        longer[4..8].copy_from_slice(&56u32.to_le_bytes());
        fix_record_crc(&mut longer);
        assert_eq!(decode(&longer, SEG_SIZE), Err(RecordError::BadLimits));

        // Clearing the hot-copy bit shrinks the formula by 8: mismatch.
        let mut not_hot = GOLDEN_HOT.to_vec();
        not_hot[22] &= !4;
        fix_record_crc(&mut not_hot);
        assert_eq!(decode(&not_hot, SEG_SIZE), Err(RecordError::BadLimits));

        // Limits are checked before the CRC.
        let mut both = no_key.clone();
        both[0] ^= 1;
        assert_eq!(decode(&both, SEG_SIZE), Err(RecordError::BadLimits));
    }

    #[test]
    fn decode_hot_copy_needs_a_valid_home() {
        // 0 (none), offset below 64, and bits above 40.
        for raw in [0u64, 1, 5 << 17, 1 << 40, u64::MAX] {
            let mut bad = valid_record();
            bad[32..40].copy_from_slice(&raw.to_le_bytes());
            fix_record_crc(&mut bad);
            assert_eq!(
                decode(&bad, SEG_SIZE),
                Err(RecordError::BadLimits),
                "home {raw:#x}"
            );
            // The home check runs after the CRC: with a stale CRC it is BadCrc.
            bad[0] ^= 1;
            assert_eq!(
                decode(&bad, SEG_SIZE),
                Err(RecordError::BadCrc),
                "home {raw:#x}"
            );
        }
    }

    #[test]
    fn decode_bad_home_with_stale_crc_is_bad_crc() {
        // Review repro: bit 40 of home set, CRC left as it was.
        let mut bad = GOLDEN_HOT.to_vec();
        bad[37] ^= 1;
        assert_eq!(decode(&bad, SEG_SIZE), Err(RecordError::BadCrc));
    }

    /// The three combinations formats.md section 6 rules out, each as bytes
    /// with a matching CRC: a hot copy in the cache class, a cache record with
    /// lsn 1, a delete record with a value.
    fn bad_combinations() -> [(&'static str, Vec<u8>); 3] {
        // GOLDEN_HOT with the durable bit cleared: a cache hot copy, lsn set to 0
        // so only the hot-copy rule is broken.
        let mut cache_hot = GOLDEN_HOT.to_vec();
        cache_hot[22] &= !1;
        cache_hot[8..16].fill(0);
        fix_record_crc(&mut cache_hot);
        // GOLDEN_CACHE with lsn 1.
        let mut cache_lsn = GOLDEN_CACHE.to_vec();
        cache_lsn[8] = 1;
        fix_record_crc(&mut cache_lsn);
        // GOLDEN_CACHE made a durable delete record that keeps its 2-byte value.
        let mut tomb_value = GOLDEN_CACHE.to_vec();
        tomb_value[22] = 0b011;
        fix_record_crc(&mut tomb_value);
        [
            ("cache hot copy", cache_hot),
            ("cache lsn 1", cache_lsn),
            ("delete with value", tomb_value),
        ]
    }

    #[test]
    fn decode_rejects_section_6_combinations_after_the_crc() {
        for (name, mut bad) in bad_combinations() {
            assert_eq!(
                decode(&bad, SEG_SIZE),
                Err(RecordError::BadLimits),
                "{name}"
            );
            bad[0] ^= 1;
            assert_eq!(decode(&bad, SEG_SIZE), Err(RecordError::BadCrc), "{name}");
        }
        // The allowed neighbours decode: a durable record with lsn 1 and no home,
        // a durable delete record with an empty value, a cache delete record.
        let mut durable_lsn = GOLDEN_CACHE.to_vec();
        durable_lsn[8] = 1;
        durable_lsn[22] = 1;
        fix_record_crc(&mut durable_lsn);
        assert!(decode(&durable_lsn, SEG_SIZE).is_ok());
        assert!(decode(&GOLDEN_TOMBSTONE, SEG_SIZE).is_ok());
        let mut cache_tomb = GOLDEN_TOMBSTONE.to_vec();
        cache_tomb[22] = 0b010;
        cache_tomb[8] = 0;
        fix_record_crc(&mut cache_tomb);
        assert!(decode(&cache_tomb, SEG_SIZE).is_ok());
    }

    #[test]
    fn decode_bad_crc() {
        let mut bad = valid_record();
        bad[0] ^= 0x80;
        assert_eq!(decode(&bad, SEG_SIZE), Err(RecordError::BadCrc));
        let mut bad = GOLDEN_CACHE.to_vec();
        bad[39] = 1; // a padding byte is covered by the CRC
        assert_eq!(decode(&bad, SEG_SIZE), Err(RecordError::BadCrc));
    }

    // -----------------------------------------------------------------------
    // encode: programmer errors
    // -----------------------------------------------------------------------

    #[test]
    #[should_panic(expected = "does not fit")]
    fn encode_into_short_buffer_panics() {
        let mut out = [0u8; 47];
        encode(&golden_hot_spec(), &mut out);
    }

    #[test]
    #[should_panic(expected = "key length 0 out of range")]
    fn encode_empty_key_panics() {
        let mut out = [0u8; 64];
        encode(&spec(b"", b"v", None), &mut out);
    }

    #[test]
    #[should_panic(expected = "key length 256 out of range")]
    fn encode_long_key_panics() {
        let mut out = [0u8; 512];
        encode(&spec(&[0u8; 256], b"", None), &mut out);
    }

    #[test]
    #[should_panic(expected = "value length 8193 out of range")]
    fn encode_long_value_panics() {
        let mut out = vec![0u8; 9000];
        encode(&spec(b"k", &[0u8; 8193], None), &mut out);
    }

    #[test]
    #[should_panic(expected = "hot copy with no home")]
    fn encode_hot_copy_with_none_home_panics() {
        let mut out = [0u8; 64];
        encode(&spec(b"k", b"", Some(Addr::NONE)), &mut out);
    }

    #[test]
    #[should_panic(expected = "hot copy outside the durable class")]
    fn encode_cache_hot_copy_panics() {
        let mut out = [0u8; 64];
        let s = RecordSpec {
            class: Class::Cache,
            lsn: 0,
            ..golden_hot_spec()
        };
        encode(&s, &mut out);
    }

    #[test]
    #[should_panic(expected = "cache record with lsn 1")]
    fn encode_cache_record_with_lsn_panics() {
        let mut out = [0u8; 64];
        let s = RecordSpec {
            lsn: 1,
            ..golden_cache_spec()
        };
        encode(&s, &mut out);
    }

    #[test]
    #[should_panic(expected = "delete record with a value of 2 bytes")]
    fn encode_delete_record_with_value_panics() {
        let mut out = [0u8; 64];
        let s = RecordSpec {
            tombstone: true,
            class: Class::Durable,
            ..golden_cache_spec()
        };
        encode(&s, &mut out);
    }

    // -----------------------------------------------------------------------
    // Acceptance 6: set_home keeps the record valid with the new home.
    // -----------------------------------------------------------------------

    #[test]
    fn set_home_rewrites_home_and_crc() {
        let s = golden_hot_spec();
        let new_home = addr(RAM_SEG_BASE + 3, SEG_SIZE - 8);
        let mut buf = GOLDEN_HOT.to_vec();
        buf.extend_from_slice(&[0xEEu8; 24]);
        set_home(&mut buf, new_home);
        let r = decode(&buf, buf.len() as u32).expect("still valid");
        assert_eq!(r.home, Some(new_home));
        assert_matches_spec(
            &r,
            &RecordSpec {
                home: Some(new_home),
                ..s
            },
        );
        assert_eq!(r.total_len, 48);
        assert_ne!(buf[0..4], GOLDEN_HOT[0..4], "crc must change");
        // Same bytes as encoding the record with the new home; tail untouched.
        assert_eq!(
            buf[..48],
            encode_vec(&RecordSpec {
                home: Some(new_home),
                ..s
            })[..]
        );
        assert!(buf[48..].iter().all(|&b| b == 0xEE));
        // And back.
        set_home(&mut buf, addr(5, 4096));
        assert_eq!(buf[..48], GOLDEN_HOT);
    }

    #[test]
    #[should_panic(expected = "not a hot copy")]
    fn set_home_on_plain_record_panics() {
        let mut buf = GOLDEN_CACHE.to_vec();
        set_home(&mut buf, addr(1, 64));
    }

    #[test]
    #[should_panic(expected = "invalid record")]
    fn set_home_on_corrupt_record_panics() {
        // Recomputing the CRC must never bless a corrupt record.
        let mut buf = GOLDEN_HOT.to_vec();
        buf[45] ^= 1;
        set_home(&mut buf, addr(1, 64));
    }

    #[test]
    #[should_panic(expected = "no home")]
    fn set_home_to_none_panics() {
        let mut buf = GOLDEN_HOT.to_vec();
        set_home(&mut buf, Addr::NONE);
    }

    // -----------------------------------------------------------------------
    // Acceptance 8: segment header roundtrip, magic, bit flips, check order.
    // -----------------------------------------------------------------------

    #[test]
    fn seg_header_roundtrips_every_field() {
        let streams = [
            Stream::D0,
            Stream::D1,
            Stream::D2,
            Stream::C(0),
            Stream::C(7),
            Stream::Ckpt,
            Stream::RamNew,
            Stream::RamHot,
        ];
        let mut out = vec![0u8; 4096];
        for stream in streams {
            for next_seg in [None, Some(SegId(0)), Some(SegId(NONE_U32 - 1))] {
                for (n32, n64) in [
                    (0u32, 0u64),
                    (1, 1),
                    (u32::MAX, u64::MAX),
                    (0x0102_0304, 0x0506_0708_090A_0B0C),
                ] {
                    let h = SegHeader {
                        stream,
                        seg_id: SegId(n32 ^ 0x55),
                        created_s: n32,
                        seg_seq: n64,
                        first_lsn: n64 ^ 0xFF,
                        next_seg,
                        epoch: n32 ^ 0xF0F0,
                        store_id: !n64,
                        chain_seq: n64.rotate_left(8),
                    };
                    out.fill(0xA5);
                    encode_seg_header(&h, &mut out);
                    assert!(out[64..].iter().all(|&b| b == 0xA5), "wrote past 64 bytes");
                    assert_eq!(decode_seg_header(&out), Ok(h));
                    assert_eq!(decode_seg_header(&out[..64]), Ok(h));
                }
            }
        }
    }

    #[test]
    #[should_panic]
    fn encode_seg_header_into_short_buffer_panics() {
        let mut out = [0u8; 63];
        encode_seg_header(&sample_header(), &mut out);
    }

    #[test]
    fn seg_header_bad_magic() {
        for i in 0..4 {
            let mut bad = GOLDEN_HEADER;
            bad[i] ^= 0x20;
            fix_header_crc(&mut bad);
            assert_eq!(
                decode_seg_header(&bad),
                Err(RecordError::BadMagic),
                "byte {i}"
            );
            // Magic is checked before version and CRC.
            bad[4] = 9;
            bad[60] ^= 1;
            assert_eq!(decode_seg_header(&bad), Err(RecordError::BadMagic));
        }
        assert_eq!(decode_seg_header(&[0u8; 64]), Err(RecordError::BadMagic));
    }

    #[test]
    fn seg_header_single_bit_flips_are_all_caught() {
        for bit in 0..64 * 8 {
            let mut bad = GOLDEN_HEADER;
            bad[bit / 8] ^= 1 << (bit % 8);
            let got = decode_seg_header(&bad);
            assert!(got.is_err(), "flip of bit {bit} accepted: {got:?}");
        }
        // Bytes past 64 are not part of the header.
        let mut long = GOLDEN_HEADER.to_vec();
        long.extend_from_slice(&[0u8; 64]);
        for bit in 64 * 8..128 * 8 {
            let mut buf = long.clone();
            buf[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(decode_seg_header(&buf), Ok(sample_header()));
        }
    }

    #[test]
    fn seg_header_check_order() {
        for n in 0..64 {
            assert_eq!(
                decode_seg_header(&GOLDEN_HEADER[..n]),
                Err(RecordError::TooShort),
                "len {n}"
            );
        }
        // Version: both bytes of the u16 count.
        for ver in [0u16, 2, 0x0101, 0xFFFF] {
            let mut bad = GOLDEN_HEADER;
            bad[4..6].copy_from_slice(&ver.to_le_bytes());
            fix_header_crc(&mut bad);
            assert_eq!(
                decode_seg_header(&bad),
                Err(RecordError::BadVersion),
                "ver {ver}"
            );
            bad[7] = 1;
            bad[60] ^= 1;
            assert_eq!(decode_seg_header(&bad), Err(RecordError::BadVersion));
        }
        // Flags and each reserved byte.
        for at in [7usize, 56, 57, 58, 59] {
            let mut bad = GOLDEN_HEADER;
            bad[at] = 0x10;
            fix_header_crc(&mut bad);
            assert_eq!(
                decode_seg_header(&bad),
                Err(RecordError::BadReserved),
                "byte {at}"
            );
            bad[6] = 3;
            bad[60] ^= 1;
            assert_eq!(decode_seg_header(&bad), Err(RecordError::BadReserved));
        }
        // Stream codes: valid exactly when formats.md 7.2 lists them.
        for code in 0..=u8::MAX {
            let mut buf = GOLDEN_HEADER;
            buf[6] = code;
            fix_header_crc(&mut buf);
            match Stream::from_code(code) {
                Some(stream) => assert_eq!(decode_seg_header(&buf).map(|h| h.stream), Ok(stream)),
                None => {
                    assert_eq!(
                        decode_seg_header(&buf),
                        Err(RecordError::BadLimits),
                        "code {code}"
                    );
                    buf[60] ^= 1;
                    assert_eq!(decode_seg_header(&buf), Err(RecordError::BadLimits));
                }
            }
        }
        let mut bad = GOLDEN_HEADER;
        bad[63] ^= 0x01;
        assert_eq!(decode_seg_header(&bad), Err(RecordError::BadCrc));
    }

    // -----------------------------------------------------------------------
    // Acceptance 5 and 9: walking a segment.
    // -----------------------------------------------------------------------

    /// A full-size segment image with a header and nothing else.
    fn empty_segment() -> Vec<u8> {
        let mut seg = vec![0u8; SEG_SIZE as usize];
        encode_seg_header(&sample_header(), &mut seg);
        seg
    }

    /// Encode a record at `offset` of `seg`; return its total_len.
    fn put(seg: &mut [u8], offset: u32, key: &[u8], value: &[u8]) -> u32 {
        encode(&spec(key, value, None), &mut seg[offset as usize..])
    }

    fn walk_all(seg: &[u8], from: u32) -> (Vec<(u32, Vec<u8>)>, WalkStop) {
        let mut seen = Vec::new();
        let stop = walk_segment(seg, from, |off, r| {
            seen.push((off, r.key.to_vec()));
            true
        });
        (seen, stop)
    }

    #[test]
    fn walk_visits_contiguous_records_then_ends() {
        let mut seg = empty_segment();
        let mut off = SEG_HDR;
        let mut want = Vec::new();
        for i in 0..50u32 {
            let key = format!("key-{i}");
            let value = vec![i as u8; (i * 13) as usize];
            want.push((off, key.clone().into_bytes()));
            off += put(&mut seg, off, key.as_bytes(), &value);
        }
        let (seen, stop) = walk_all(&seg, SEG_HDR);
        assert_eq!(stop, WalkStop::End);
        assert_eq!(seen.len(), 50);
        assert_eq!(seen, want);
    }

    #[test]
    fn walk_on_empty_segment_ends_without_visiting() {
        let seg = empty_segment();
        let (seen, stop) = walk_all(&seg, SEG_HDR);
        assert!(seen.is_empty());
        assert_eq!(stop, WalkStop::End);
    }

    #[test]
    fn walk_skips_zero_runs_to_the_next_block() {
        let mut seg = empty_segment();
        let mut want = Vec::new();
        // Three records from 64; zeros after them up to the end of block 0.
        let mut off = SEG_HDR;
        for key in [b"a0", b"a1", b"a2"] {
            want.push(off);
            off += put(&mut seg, off, key, &[1u8; 100]);
        }
        // Next record at the start of block 1.
        let b1 = BLOCK;
        want.push(b1);
        // This one ends exactly at the start of block 3 (spans blocks 1 and 2).
        let len = put(
            &mut seg,
            b1,
            &[9u8; 255],
            &[2u8; (2 * BLOCK - 32 - 255) as usize],
        );
        assert_eq!(b1 + len, 3 * BLOCK);
        // Block 3 starts with zeros: the walk must go to block 4, not stay at 3.
        let b4 = 4 * BLOCK;
        want.push(b4);
        let len = put(&mut seg, b4, b"b4", &[3u8; 50]);
        // A valid record hidden mid-block after a zero run: never visited.
        put(&mut seg, b4 + len + 64, b"hidden", &[4u8; 10]);
        // Next visited record at block 5.
        let b5 = 5 * BLOCK;
        want.push(b5);
        put(&mut seg, b5, b"b5", b"");
        // The last block: one record filling it up to 40 bytes from the end,
        // then a 40-byte record ending exactly at SEG_SIZE.
        let last = SEG_SIZE - BLOCK;
        want.push(last);
        let len = put(
            &mut seg,
            last,
            &[5u8; 255],
            &[6u8; (BLOCK - 40 - 32 - 255) as usize],
        );
        assert_eq!(last + len, SEG_SIZE - 40);
        want.push(SEG_SIZE - 40);
        assert_eq!(put(&mut seg, SEG_SIZE - 40, b"z", b""), 40);

        let (seen, stop) = walk_all(&seg, SEG_HDR);
        assert_eq!(stop, WalkStop::End);
        let offsets: Vec<u32> = seen.iter().map(|&(o, _)| o).collect();
        assert_eq!(offsets, want);
        assert!(!seen.iter().any(|(_, k)| k == b"hidden"));
    }

    #[test]
    fn walk_zero_at_block_start_moves_one_whole_block() {
        // A zero total_len exactly at a block start jumps to the next block.
        let mut seg = empty_segment();
        let len = put(
            &mut seg,
            SEG_HDR,
            b"k",
            &[0u8; (BLOCK - SEG_HDR - 32 - 1) as usize],
        );
        assert_eq!(SEG_HDR + len, BLOCK);
        put(&mut seg, 2 * BLOCK, b"two", b"");
        let (seen, stop) = walk_all(&seg, SEG_HDR);
        assert_eq!(stop, WalkStop::End);
        let offsets: Vec<u32> = seen.iter().map(|&(o, _)| o).collect();
        assert_eq!(offsets, [SEG_HDR, 2 * BLOCK]);
        // Starting the walk on that zero block start gives the same.
        let (seen, _) = walk_all(&seg, BLOCK);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, 2 * BLOCK);
    }

    #[test]
    fn walk_ends_when_less_than_40_bytes_remain() {
        let mut seg = empty_segment();
        let last = SEG_SIZE - BLOCK;
        // Ends 32 bytes before SEG_SIZE; the tail is garbage but too short to hold a record.
        let len = put(
            &mut seg,
            last,
            &[5u8; 255],
            &[6u8; (BLOCK - 32 - 32 - 255) as usize],
        );
        assert_eq!(last + len, SEG_SIZE - 32);
        seg[(SEG_SIZE - 32) as usize..].fill(0xFF);
        let (seen, stop) = walk_all(&seg, last);
        assert_eq!(seen.len(), 1);
        assert_eq!(stop, WalkStop::End);
        // A start past the end is also just the end.
        for from in [SEG_SIZE - 32, SEG_SIZE, SEG_SIZE + 8, u32::MAX - 7] {
            assert_eq!(
                walk_all(&seg, from),
                (Vec::new(), WalkStop::End),
                "from {from}"
            );
        }
    }

    #[test]
    fn walk_stops_at_the_first_invalid_record() {
        let mut seg = empty_segment();
        let mut offs = Vec::new();
        let mut off = SEG_HDR;
        for i in 0..6u8 {
            offs.push(off);
            off += put(&mut seg, off, &[b'k', i], &[i; 30]);
        }
        // Corrupt records 3 and 5 (0-based 2 and 4): the walk stops at record 3.
        seg[offs[2] as usize + 40] ^= 1;
        seg[offs[4] as usize + 40] ^= 1;
        let (seen, stop) = walk_all(&seg, SEG_HDR);
        assert_eq!(seen.iter().map(|&(o, _)| o).collect::<Vec<_>>(), offs[..2]);
        assert_eq!(
            stop,
            WalkStop::Invalid {
                offset: offs[2],
                err: RecordError::BadCrc
            }
        );
        // The error kind is passed through.
        seg[offs[2] as usize + 23] = 2;
        let (_, stop) = walk_all(&seg, SEG_HDR);
        assert_eq!(
            stop,
            WalkStop::Invalid {
                offset: offs[2],
                err: RecordError::BadVersion
            }
        );
    }

    #[test]
    fn walk_record_past_segment_end_is_invalid() {
        let mut seg = empty_segment();
        let last = SEG_SIZE - BLOCK;
        let big = encode_vec(&spec(&[1u8; 255], &[2u8; 8192], None));
        seg[last as usize..].copy_from_slice(&big[..BLOCK as usize]);
        let (seen, stop) = walk_all(&seg, last);
        assert!(seen.is_empty());
        assert_eq!(
            stop,
            WalkStop::Invalid {
                offset: last,
                err: RecordError::BadLength
            }
        );
    }

    #[test]
    fn walk_on_short_image_treats_its_length_as_the_end() {
        let mut seg = vec![0u8; 2 * BLOCK as usize];
        encode_seg_header(&sample_header(), &mut seg);
        let len = put(&mut seg, SEG_HDR, b"a", b"");
        put(&mut seg, SEG_HDR + len, b"b", b"");
        put(&mut seg, BLOCK, b"c", b"");
        let (seen, stop) = walk_all(&seg, SEG_HDR);
        assert_eq!(seen.len(), 3);
        assert_eq!(stop, WalkStop::End);
        // A record running past the image is invalid.
        let cut = &seg[..(BLOCK + 32) as usize];
        assert_eq!(walk_all(cut, BLOCK).1, WalkStop::End);
        let cut = &seg[..(BLOCK + 40 + 8) as usize];
        assert_eq!(
            walk_all(cut, BLOCK),
            (vec![(BLOCK, b"c".to_vec())], WalkStop::End)
        );
        let mut long = seg.clone();
        put(&mut long, BLOCK, b"c", &[0u8; 100]);
        let cut = &long[..(BLOCK + 64) as usize];
        assert_eq!(
            walk_all(cut, BLOCK).1,
            WalkStop::Invalid {
                offset: BLOCK,
                err: RecordError::BadLength
            }
        );
    }

    // Acceptance 9.
    #[test]
    fn walk_stopped_resumes_at_the_next_record() {
        let mut seg = empty_segment();
        let mut offs = Vec::new();
        let mut off = SEG_HDR;
        for i in 0..5u8 {
            offs.push(off);
            off += put(&mut seg, off, &[b'r', i], &vec![i; 20 * i as usize]);
        }
        let mut calls = Vec::new();
        let stop = walk_segment(&seg, SEG_HDR, |o, _| {
            calls.push(o);
            calls.len() < 2
        });
        assert_eq!(calls, offs[..2]);
        assert_eq!(stop, WalkStop::Stopped { offset: offs[2] });
        let WalkStop::Stopped { offset } = stop else {
            unreachable!()
        };
        let (rest, stop) = walk_all(&seg, offset);
        assert_eq!(rest.iter().map(|&(o, _)| o).collect::<Vec<_>>(), offs[2..]);
        assert_eq!(rest[0].1, [b'r', 2]);
        assert_eq!(stop, WalkStop::End);
    }

    /// Walk with an `f` that stops at the `n`-th call; return the offsets seen.
    fn walk_stop_at(seg: &[u8], from: u32, n: usize) -> (Vec<u32>, WalkStop) {
        let mut calls = Vec::new();
        let stop = walk_segment(seg, from, |o, _| {
            calls.push(o);
            calls.len() < n
        });
        (calls, stop)
    }

    #[test]
    fn walk_stopped_skips_zero_runs_to_the_next_record() {
        // Review repro: 40-byte records at 64, 104 and 4096, zeros between.
        let mut seg = empty_segment();
        assert_eq!(put(&mut seg, 64, b"a", b""), 40);
        assert_eq!(put(&mut seg, 104, b"b", b""), 40);
        assert_eq!(put(&mut seg, 4096, b"c", b""), 40);
        let (calls, stop) = walk_stop_at(&seg, SEG_HDR, 2);
        assert_eq!(calls, [64, 104]);
        assert_eq!(stop, WalkStop::Stopped { offset: 4096 });
        assert_eq!(
            walk_all(&seg, 4096),
            (vec![(4096, b"c".to_vec())], WalkStop::End)
        );
        // Several zero blocks in between are skipped the same way.
        let mut seg = empty_segment();
        put(&mut seg, 64, b"a", b"");
        put(&mut seg, 5 * BLOCK, b"f", b"");
        let (calls, stop) = walk_stop_at(&seg, SEG_HDR, 1);
        assert_eq!(calls, [64]);
        assert_eq!(stop, WalkStop::Stopped { offset: 5 * BLOCK });
    }

    #[test]
    fn walk_stopped_with_no_next_record_is_the_segment_end() {
        // Last record followed only by zeros.
        let mut seg = empty_segment();
        put(&mut seg, SEG_HDR, b"only", b"v");
        let (calls, stop) = walk_stop_at(&seg, SEG_HDR, 1);
        assert_eq!(calls, [SEG_HDR]);
        assert_eq!(stop, WalkStop::Stopped { offset: SEG_SIZE });
        assert_eq!(walk_all(&seg, SEG_SIZE), (Vec::new(), WalkStop::End));

        // Last record ending exactly at SEG_SIZE.
        let mut seg = empty_segment();
        assert_eq!(put(&mut seg, SEG_SIZE - 40, b"z", b""), 40);
        let (calls, stop) = walk_stop_at(&seg, SEG_SIZE - 40, 1);
        assert_eq!(calls, [SEG_SIZE - 40]);
        assert_eq!(stop, WalkStop::Stopped { offset: SEG_SIZE });

        // Last record leaving less than 40 bytes of garbage.
        let mut seg = empty_segment();
        let last = SEG_SIZE - BLOCK;
        put(
            &mut seg,
            last,
            &[5u8; 255],
            &[6u8; (BLOCK - 32 - 32 - 255) as usize],
        );
        seg[(SEG_SIZE - 32) as usize..].fill(0xFF);
        assert_eq!(
            walk_stop_at(&seg, last, 1).1,
            WalkStop::Stopped { offset: SEG_SIZE }
        );

        // A short image whose length is not a multiple of 8: its end, rounded
        // down so it stays a valid `from`.
        let mut seg = vec![0u8; 2 * BLOCK as usize + 5];
        encode_seg_header(&sample_header(), &mut seg);
        put(&mut seg, SEG_HDR, b"a", b"");
        let (_, stop) = walk_stop_at(&seg, SEG_HDR, 1);
        assert_eq!(stop, WalkStop::Stopped { offset: 2 * BLOCK });
        assert_eq!(walk_all(&seg, 2 * BLOCK), (Vec::new(), WalkStop::End));
    }

    #[test]
    fn walk_stopped_before_an_invalid_record_points_at_it() {
        let mut seg = empty_segment();
        put(&mut seg, 64, b"a", b"");
        let off = put(&mut seg, BLOCK, b"b", b"");
        assert_eq!(off, 40);
        seg[BLOCK as usize + 33] ^= 1; // corrupt record "b"
        let (calls, stop) = walk_stop_at(&seg, SEG_HDR, 1);
        assert_eq!(calls, [64]);
        assert_eq!(stop, WalkStop::Stopped { offset: BLOCK });
        assert_eq!(
            walk_all(&seg, BLOCK).1,
            WalkStop::Invalid {
                offset: BLOCK,
                err: RecordError::BadCrc
            }
        );
    }

    #[test]
    fn walk_never_reads_past_seg_size() {
        // The slice holds the start of the next segment: a valid record at
        // SEG_SIZE must never be visited.
        let mut seg = vec![0u8; (SEG_SIZE + BLOCK) as usize];
        encode_seg_header(&sample_header(), &mut seg);
        put(&mut seg, SEG_SIZE, b"next", b"segment");
        assert_eq!(walk_all(&seg, SEG_HDR), (Vec::new(), WalkStop::End));
        // Same from a record ending exactly at SEG_SIZE before it.
        put(&mut seg, SEG_SIZE - 40, b"z", b"");
        assert_eq!(
            walk_all(&seg, SEG_SIZE - 40),
            (vec![(SEG_SIZE - 40, b"z".to_vec())], WalkStop::End)
        );
        let (_, stop) = walk_stop_at(&seg, SEG_SIZE - 40, 1);
        assert_eq!(stop, WalkStop::Stopped { offset: SEG_SIZE });
        // A record crossing SEG_SIZE is invalid even though the slice has its bytes.
        let mut seg = vec![0u8; (SEG_SIZE + BLOCK) as usize];
        let last = SEG_SIZE - BLOCK;
        let len = put(&mut seg, last, &[1u8; 255], &[2u8; 4000]);
        assert!(last + len > SEG_SIZE);
        assert!(decode(&seg[last as usize..], u32::MAX).is_ok());
        assert_eq!(
            walk_all(&seg, last),
            (
                Vec::new(),
                WalkStop::Invalid {
                    offset: last,
                    err: RecordError::BadLength
                }
            )
        );
    }

    #[test]
    fn walk_record_refs_borrow_the_segment() {
        let mut seg = empty_segment();
        put(&mut seg, SEG_HDR, b"key", b"value");
        let mut keep: Vec<RecordRef> = Vec::new();
        walk_segment(&seg, SEG_HDR, |_, r| {
            keep.push(r);
            true
        });
        assert_eq!(keep.len(), 1);
        assert_eq!(keep[0].key, b"key");
        assert_eq!(keep[0].value, b"value");
        assert_eq!(keep[0].epoch, 0x8000_0003);
    }
}
