//! Non-binding CPU read-prefetch hints with a no-op fallback.

/// Issues a non-binding CPU read-prefetch hint for the cache line containing
/// `value`.
///
/// Pure hint: does not read or modify observable program state and falls back
/// to a no-op on targets without an intrinsic.
#[inline(always)]
pub fn prefetch_read<T>(value: &T) {
    prefetch_ptr(core::ptr::from_ref(value).cast::<i8>());
}

/// Issues a non-binding CPU read-prefetch hint for the cache line containing
/// `bytes[offset]`, if `offset < bytes.len()`.
#[inline(always)]
pub fn prefetch_bytes(bytes: &[u8], offset: usize) {
    if let Some(byte) = bytes.get(offset) {
        prefetch_ptr(core::ptr::from_ref(byte).cast::<i8>());
    }
}

#[inline(always)]
fn prefetch_ptr(ptr: *const i8) {
    #[cfg(all(target_arch = "x86_64", target_feature = "sse"))]
    {
        // SAFETY: `_mm_prefetch` with `_MM_HINT_T0` is an architectural
        // non-faulting prefetch hint available on every baseline x86_64 target
        // (SSE is always enabled). It has no observable side effects.
        unsafe {
            core::arch::x86_64::_mm_prefetch(ptr, core::arch::x86_64::_MM_HINT_T0);
        }
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "sse")))]
    {
        let _ = ptr;
    }
}
