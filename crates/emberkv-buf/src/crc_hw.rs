//! Instruction CRC32C with three independent registers for long inputs.

/// Update an uncomplemented Castagnoli register, if the CPU supports CRC32C.
/// The caller owns the initial value, final XOR and software fallback.
#[inline]
pub fn crc32c_hardware_update(state: u32, data: &[u8]) -> Option<u32> {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.2") {
        // SAFETY: the CPU detection above checks the feature required by update.
        return Some(unsafe { accelerated::update(state, data) });
    }
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("crc") {
        // SAFETY: the CPU detection above checks the feature required by update.
        return Some(unsafe { accelerated::update(state, data) });
    }
    let _ = (state, data);
    None
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod accelerated {
    #[cfg(target_arch = "aarch64")]
    use core::arch::aarch64::{__crc32cb as byte, __crc32ch as half, __crc32cw as word};
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::{_mm_crc32_u16 as half, _mm_crc32_u32 as word, _mm_crc32_u8 as byte};

    const CRC32C_POLY_REFLECTED: u32 = 0x82F6_3B78;
    const CRC32C_TABLE_LEN: usize = 256;

    const STREAM_BYTES: usize = 256;
    const BLOCK_BYTES: usize = 3 * STREAM_BYTES;

    #[inline]
    #[cfg_attr(target_arch = "x86_64", target_feature(enable = "sse4.2"))]
    #[cfg_attr(target_arch = "aarch64", target_feature(enable = "crc"))]
    fn wide(state: u32, bytes: [u8; 8]) -> u32 {
        let value = u64::from_le_bytes(bytes);
        #[cfg(target_arch = "aarch64")]
        {
            core::arch::aarch64::__crc32cd(state, value)
        }
        #[cfg(target_arch = "x86_64")]
        {
            core::arch::x86_64::_mm_crc32_u64(u64::from(state), value) as u32
        }
    }

    /// Each row advances the contribution of one register byte through
    /// STREAM_BYTES zero bytes. The register transition is linear over XOR.
    static ADVANCE: [[u32; CRC32C_TABLE_LEN]; 4] = advance_table();

    const fn advance_table() -> [[u32; CRC32C_TABLE_LEN]; 4] {
        let mut table = [[0; CRC32C_TABLE_LEN]; 4];
        let mut row = 0;
        while row < table.len() {
            let mut bit = 0;
            while bit < 8 {
                let mut state = 1 << (row * 8 + bit);
                let mut remaining = STREAM_BYTES * 8;
                while remaining > 0 {
                    let polynomial = if state & 1 == 1 {
                        CRC32C_POLY_REFLECTED
                    } else {
                        0
                    };
                    state = (state >> 1) ^ polynomial;
                    remaining -= 1;
                }
                let mask = 1 << bit;
                let mut entry = mask;
                while entry < CRC32C_TABLE_LEN {
                    if entry & mask != 0 {
                        table[row][entry] = state ^ table[row][entry ^ mask];
                    }
                    entry += 1;
                }
                bit += 1;
            }
            row += 1;
        }
        table
    }

    #[inline]
    fn advance(state: u32) -> u32 {
        let [a, b, c, d] = state.to_le_bytes();
        ADVANCE[0][usize::from(a)]
            ^ ADVANCE[1][usize::from(b)]
            ^ ADVANCE[2][usize::from(c)]
            ^ ADVANCE[3][usize::from(d)]
    }

    #[cfg_attr(target_arch = "x86_64", target_feature(enable = "sse4.2"))]
    #[cfg_attr(target_arch = "aarch64", target_feature(enable = "crc"))]
    pub(super) fn update(mut state: u32, data: &[u8]) -> u32 {
        let (blocks, rest) = data.as_chunks::<BLOCK_BYTES>();
        for block in blocks {
            let (a, rest) = block.split_first_chunk::<STREAM_BYTES>().unwrap();
            let (b, c) = rest.split_first_chunk::<STREAM_BYTES>().unwrap();
            let mut second = 0;
            let mut third = 0;
            for ((a, b), c) in a
                .as_chunks::<8>()
                .0
                .iter()
                .zip(b.as_chunks::<8>().0)
                .zip(c.as_chunks::<8>().0)
            {
                state = wide(state, *a);
                second = wide(second, *b);
                third = wide(third, *c);
            }
            state = advance(advance(state) ^ second) ^ third;
        }

        let (words, tail) = rest.as_chunks::<8>();
        for &bytes in words {
            state = wide(state, bytes);
        }
        let tail = if let Some((bytes, tail)) = tail.split_first_chunk::<4>() {
            state = word(state, u32::from_le_bytes(*bytes));
            tail
        } else {
            tail
        };
        let tail = if let Some((bytes, tail)) = tail.split_first_chunk::<2>() {
            state = half(state, u16::from_le_bytes(*bytes));
            tail
        } else {
            tail
        };
        if let [last] = *tail {
            state = byte(state, last);
        }
        state
    }
}
