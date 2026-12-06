//! Pure-Rust IEEE 802.3 CRC32 (polynomial `0xEDB88320`, reflected).

/// CRC32 lookup table generated at compile time (no external dependencies).
pub const CRC32_TABLE: [u32; 256] = build_table();

const CRC32_POLYNOMIAL: u32 = 0xEDB8_8320;

const fn build_table() -> [u32; 256] {
    let mut table = [0_u32; 256];
    let mut index = 0_usize;
    while index < 256 {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 != 0 {
                (value >> 1) ^ CRC32_POLYNOMIAL
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
}

/// Computes the CRC32 of `bytes`, starting from the standard initial value.
#[must_use]
pub fn crc32(bytes: &[u8]) -> u32 {
    crc32_append(!0, bytes) ^ !0
}

/// Continues a CRC32 computation started with `!0` (or a previous append).
#[must_use]
pub fn crc32_append(crc: u32, bytes: &[u8]) -> u32 {
    let mut state = crc;
    for byte in bytes {
        let index = ((state ^ u32::from(*byte)) & 0xFF) as usize;
        state = (state >> 8) ^ CRC32_TABLE[index];
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_check_values() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"a"), 0xE8B7_BE43);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(&[0xFF; 32]), 0xFF6C_AB0B);
    }

    #[test]
    fn chunked_equals_single_pass() {
        let data = b"takyonic-crc32-streaming-check";
        let expected = crc32(data);
        let mut state = !0;
        for chunk in data.chunks(3) {
            state = crc32_append(state, chunk);
        }
        assert_eq!(state ^ !0, expected);
        assert_eq!(CRC32_TABLE[1], 0x7707_3096);
    }
}
