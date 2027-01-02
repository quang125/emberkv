//! 4096-byte aligned buffers, the ALIGN constant, runtime-dispatched
//! hardware CRC32C, and non-binding CPU read-prefetch hints.
//!
//! [`AlignedBuf`] is a fixed-size, zero-initialised heap buffer whose start
//! address and length are multiples of [`ALIGN`], as `O_DIRECT` requires.
//! Every `unsafe` operation of [`AlignedBuf`] is confined to this file;
//! `crc_hw` confines the runtime-dispatched CRC32C intrinsic call and
//! `prefetch` confines the non-binding prefetch hint.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::alloc::{self, Layout};
use std::fmt;
use std::ptr::NonNull;

mod crc_hw;
mod prefetch;

pub use crc_hw::crc32c_hardware_update;
pub use prefetch::{prefetch_bytes, prefetch_read};

/// Alignment of I/O buffers in bytes. Declared only here; the core defines
/// `BLOCK` from it (docs/formats.md section 1).
pub const ALIGN: usize = 4096;

/// Number of leading bytes shown by the `Debug` impl.
const DEBUG_HEAD_BYTES: usize = 16;

/// An owned, zero-initialised heap buffer aligned to [`ALIGN`].
///
/// Invariants: `ptr` points to a live allocation made with `layout`;
/// `layout.align() == ALIGN`; `layout.size()` is a non-zero multiple of `ALIGN`.
pub struct AlignedBuf {
    ptr: NonNull<u8>,
    layout: Layout,
}

impl AlignedBuf {
    /// Allocates a zero-filled buffer of `len` bytes.
    ///
    /// Returns `None` unless `len` is greater than 0 and a multiple of
    /// [`ALIGN`], or when `len` is too large to describe as a `Layout`.
    /// Aborts through `handle_alloc_error` when the allocator is out of memory.
    pub fn zeroed(len: usize) -> Option<AlignedBuf> {
        if len == 0 || !len.is_multiple_of(ALIGN) {
            return None;
        }
        let layout = Layout::from_size_align(len, ALIGN).ok()?;
        Some(Self::alloc(layout))
    }

    /// Allocates zeroed memory for a layout that already meets the invariants.
    fn alloc(layout: Layout) -> AlignedBuf {
        debug_assert!(layout.size() > 0 && layout.align() == ALIGN);
        // SAFETY: every caller passes a layout whose size is a non-zero
        // multiple of ALIGN (checked in `zeroed`, or copied from an existing
        // AlignedBuf), so the size is non-zero as `alloc_zeroed` requires.
        let raw = unsafe { alloc::alloc_zeroed(layout) };
        match NonNull::new(raw) {
            Some(ptr) => AlignedBuf { ptr, layout },
            None => alloc::handle_alloc_error(layout),
        }
    }

    /// Length in bytes; a non-zero multiple of [`ALIGN`].
    pub fn len(&self) -> usize {
        self.layout.size()
    }

    /// Always `false`: a buffer is never empty. Provided alongside `len`.
    pub fn is_empty(&self) -> bool {
        self.layout.size() == 0
    }

    /// The whole buffer as a byte slice.
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `ptr` is valid for reads of `len()` bytes for as long as
        // `self` lives, the memory was zero-initialised at allocation, and the
        // shared borrow of `self` prevents any mutable alias meanwhile.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len()) }
    }

    /// The whole buffer as a mutable byte slice.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `ptr` is valid for reads and writes of `len()` bytes, the
        // memory is initialised, and the exclusive borrow of `self` guarantees
        // no other reference to the buffer exists while the slice lives.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len()) }
    }

    /// Start address of the buffer; a multiple of [`ALIGN`].
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    /// Mutable start address of the buffer; a multiple of [`ALIGN`].
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.ptr.as_ptr()
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: `ptr` was returned by `alloc_zeroed` with exactly
        // `self.layout`, and it is freed only here, once, when the owner drops.
        unsafe { alloc::dealloc(self.ptr.as_ptr(), self.layout) }
    }
}

impl Clone for AlignedBuf {
    /// Copies the contents into a newly allocated buffer of the same length.
    fn clone(&self) -> AlignedBuf {
        let mut copy = Self::alloc(self.layout);
        copy.as_mut_slice().copy_from_slice(self.as_slice());
        copy
    }
}

impl fmt::Debug for AlignedBuf {
    /// Prints the length and the first 16 bytes in hex.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let all = self.as_slice();
        let head = all.get(..DEBUG_HEAD_BYTES).unwrap_or(all);
        f.debug_struct("AlignedBuf")
            .field("len", &self.len())
            .field("head", &HexBytes(head))
            .finish()
    }
}

/// Formats a byte slice as contiguous lowercase hex.
struct HexBytes<'a>(&'a [u8]);

impl fmt::Debug for HexBytes<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE_MIB: usize = 1_048_576;
    /// Alignment required by the spec, fixed independently of `ALIGN` so the
    /// tests catch a change to the constant.
    const REQUIRED_ALIGN: usize = 4096;

    #[test]
    fn align_is_4096() {
        assert_eq!(ALIGN, 4096);
    }

    #[test]
    fn pointer_is_aligned_for_all_sizes() {
        for len in [4096, 8192, ONE_MIB] {
            let Some(mut buf) = AlignedBuf::zeroed(len) else {
                panic!("zeroed({len}) returned None");
            };
            assert_eq!(buf.len(), len);
            assert!(!buf.is_empty());
            assert_eq!(
                buf.as_ptr() as usize % REQUIRED_ALIGN,
                0,
                "as_ptr len={len}"
            );
            assert_eq!(
                buf.as_mut_ptr() as usize % REQUIRED_ALIGN,
                0,
                "as_mut_ptr len={len}"
            );
            assert_eq!(buf.as_slice().as_ptr() as usize % REQUIRED_ALIGN, 0);
            assert_eq!(buf.as_slice().len(), len);
            assert_eq!(buf.as_mut_slice().len(), len);
        }
    }

    #[test]
    fn initial_contents_are_zero() {
        for len in [4096, 8192, ONE_MIB] {
            let Some(buf) = AlignedBuf::zeroed(len) else {
                panic!("zeroed({len}) returned None");
            };
            assert!(buf.as_slice().iter().all(|&b| b == 0), "len={len}");
        }
    }

    #[test]
    fn zeroed_rejects_bad_lengths() {
        assert!(AlignedBuf::zeroed(0).is_none());
        assert!(AlignedBuf::zeroed(100).is_none());
        assert!(AlignedBuf::zeroed(ALIGN - 1).is_none());
        assert!(AlignedBuf::zeroed(ALIGN + 1).is_none());
        // A multiple of ALIGN too large for any Layout.
        assert!(AlignedBuf::zeroed(usize::MAX / ALIGN * ALIGN).is_none());
    }

    #[test]
    fn clone_copies_contents_to_new_address() {
        let Some(mut buf) = AlignedBuf::zeroed(8192) else {
            panic!("zeroed returned None");
        };
        for (i, b) in buf.as_mut_slice().iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let mut copy = buf.clone();
        assert_eq!(copy.len(), buf.len());
        assert_eq!(copy.as_slice(), buf.as_slice());
        assert_ne!(copy.as_ptr(), buf.as_ptr());
        assert_eq!(copy.as_ptr() as usize % REQUIRED_ALIGN, 0);
        // The copy owns its own memory.
        copy.as_mut_slice()[0] = 0xAA;
        assert_eq!(buf.as_slice()[0], 0);
    }

    #[test]
    fn write_then_read_full_mib() {
        let Some(mut buf) = AlignedBuf::zeroed(ONE_MIB) else {
            panic!("zeroed returned None");
        };
        let pattern = |i: usize| (i.wrapping_mul(31) ^ (i >> 8)) as u8;
        for (i, b) in buf.as_mut_slice().iter_mut().enumerate() {
            *b = pattern(i);
        }
        let s = buf.as_slice();
        assert_eq!(s.len(), ONE_MIB);
        assert!(s.iter().enumerate().all(|(i, &b)| b == pattern(i)));
    }

    #[test]
    fn debug_shows_len_and_head_and_is_short() {
        let Some(mut buf) = AlignedBuf::zeroed(ONE_MIB) else {
            panic!("zeroed returned None");
        };
        let head: [u8; 16] = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        // Every byte past the first 16 is non-zero and known, so any of them
        // leaking into the output would change the exact string below.
        buf.as_mut_slice().fill(0x5a);
        buf.as_mut_slice()[..16].copy_from_slice(&head);
        let s = format!("{buf:?}");
        assert_eq!(
            s,
            "AlignedBuf { len: 1048576, head: 00112233445566778899aabbccddeeff }"
        );
        assert!(s.len() < 200, "{} chars: {s}", s.len());
    }

    /// Bitwise Castagnoli (CRC32C) reference over an uncomplemented register.
    fn crc32c_ref_update(mut state: u32, data: &[u8]) -> u32 {
        const POLY: u32 = 0x82F6_3B78;
        for &byte in data {
            state ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (state & 1).wrapping_neg();
                state = (state >> 1) ^ (POLY & mask);
            }
        }
        state
    }

    #[test]
    fn crc32c_hardware_update_matches_reference_across_lengths_states_and_alignments() {
        let mut buf = vec![0u8; 2312 + 16];
        for (i, b) in buf.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(131)) ^ (i >> 3) ^ 0xA5) as u8;
        }
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("sse4.2") {
            assert!(
                crc32c_hardware_update(u32::MAX, &buf[..64]).is_some(),
                "SSE4.2 host must use hardware CRC32C"
            );
        }
        #[cfg(target_arch = "aarch64")]
        if std::arch::is_aarch64_feature_detected!("crc") {
            assert!(
                crc32c_hardware_update(u32::MAX, &buf[..64]).is_some(),
                "AArch64 CRC host must use hardware CRC32C"
            );
        }
        let Some(_) = crc32c_hardware_update(0, &[]) else {
            return;
        };

        // Cover every length from 0 to 2312 (more than 3 interleaved 768-byte blocks)
        // with arbitrary initial states.
        let states = [0u32, u32::MAX, 0x1234_5678, 0xDEAD_BEEF];
        for len in 0..=2312 {
            let state = states[len % states.len()];
            let data = &buf[..len];
            let got = crc32c_hardware_update(state, data).expect("hardware supported");
            let want = crc32c_ref_update(state, data);
            assert_eq!(got, want, "len={len}, state={state:#x}");
        }

        // Unaligned offsets 0..16 across tail and multi-block boundaries.
        for align in 0..16 {
            for len in [0, 1, 2, 3, 4, 7, 8, 15, 16, 767, 768, 769, 1536, 2312] {
                let data = &buf[align..align + len];
                for &state in &states {
                    let got = crc32c_hardware_update(state, data).expect("hardware supported");
                    let want = crc32c_ref_update(state, data);
                    assert_eq!(got, want, "align={align}, len={len}, state={state:#x}");
                }
            }
        }

        // Incremental chaining matches one-shot update.
        let whole = &buf[3..3 + 1800];
        let want = crc32c_ref_update(0xCAFE_BABE, whole);
        let mid = crc32c_hardware_update(0xCAFE_BABE, &whole[..773]).expect("hardware supported");
        let got = crc32c_hardware_update(mid, &whole[773..]).expect("hardware supported");
        assert_eq!(got, want);
    }

    #[test]
    fn prefetch_hints_are_safe_noops_on_valid_and_out_of_bounds_inputs() {
        let data = [42u8; 256];
        prefetch_read(&data);
        prefetch_read(&data[0]);
        prefetch_bytes(&data, 0);
        prefetch_bytes(&data, 64);
        prefetch_bytes(&data, 255);
        prefetch_bytes(&data, 256);
        prefetch_bytes(&data, usize::MAX);
        prefetch_bytes(&[], 0);
        assert_eq!(data[0], 42);
    }
}
