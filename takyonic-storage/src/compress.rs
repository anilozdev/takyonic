//! Zero-dependency, `#![forbid(unsafe_code)]` LZ4-style block compression.
//!
//! The encoder is a single-pass LZ77 variant: a 4 KiB table of `u32` slots
//! indexes 4-byte sequences, and each match is limited to a 64 KiB
//! (`u16::MAX`) backward window. Tokens follow the classic LZ4 layout
//! `(literal_len, match_len_minus_4)` with extended-length byte runs, little
//! endian `u16` offsets, and `MIN_MATCH = 4`.
//!
//! On-disk block frame (wrapping the existing uncompressed `TKBL` block):
//!
//! ```text
//! 0..1    CODEC (u8): 0 = None (raw), 1 = Lz4Fast
//! 1..5    UNCOMPRESSED_LEN (u32 LE)
//! 5..N    PAYLOAD (raw bytes or LZ4 token stream)
//! N..N+4  CRC32 (u32 LE over every preceding byte of this frame)
//! ```
//!
//! The frame CRC is validated *before* decompression, and the declared
//! `UNCOMPRESSED_LEN` is capped at [`MAX_BLOCK_BYTES`], so malformed or
//! adversarial inputs fail with [`StorageError::Corruption`] instead of
//! panicking or exhausting memory.

use crate::crc32::crc32;
use crate::error::{Result, StorageError};

/// Smallest match the encoder emits and the decoder accepts (bytes).
pub const MIN_MATCH: usize = 4;
/// Largest decompressed block the decoder will ever allocate (16 MiB).
pub const MAX_BLOCK_BYTES: usize = 16 * 1024 * 1024;
/// Number of hash-table slots (2^13 = 8,192).
pub const HASH_SIZE: usize = 8192;
/// Bits used by the 4-byte-sequence hash function.
pub const HASH_BITS: u32 = 13;
/// Largest permitted back-reference distance.
pub const WINDOW_SIZE: usize = u16::MAX as usize;

/// Codec byte written into an SSTable data-block frame.
pub const BLOCK_CODEC_NONE: u8 = 0;
/// Codec byte for [`CompressionCodec::Lz4Fast`].
pub const BLOCK_CODEC_LZ4_FAST: u8 = 1;
/// Fixed bytes preceding a frame payload (`codec` + `uncompressed_len`).
pub const BLOCK_FRAME_HEADER_SIZE: usize = 5;
/// Trailing CRC32 bytes of a frame.
pub const BLOCK_FRAME_CRC_SIZE: usize = 4;
/// Total per-block framing overhead.
pub const BLOCK_FRAME_OVERHEAD: usize = BLOCK_FRAME_HEADER_SIZE + BLOCK_FRAME_CRC_SIZE;

/// Compression algorithm requested for SSTable data blocks.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum CompressionCodec {
    /// Store data blocks verbatim (only the frame header and CRC are added).
    None,
    /// Single-pass LZ4-style byte compression with automatic raw fallback.
    #[default]
    Lz4Fast,
}

impl CompressionCodec {
    /// Returns the stable on-disk codec byte.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::None => BLOCK_CODEC_NONE,
            Self::Lz4Fast => BLOCK_CODEC_LZ4_FAST,
        }
    }

    /// Parses a codec byte; unknown values are rejected with `None`.
    #[must_use]
    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            BLOCK_CODEC_NONE => Some(Self::None),
            BLOCK_CODEC_LZ4_FAST => Some(Self::Lz4Fast),
            _ => None,
        }
    }
}

fn corruption(reason: &str) -> StorageError {
    StorageError::Corruption {
        reason: reason.to_owned(),
    }
}

fn read_u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn hash_sequence(value: u32) -> usize {
    (value.wrapping_mul(0x9E37_79B9) >> (32 - HASH_BITS)) as usize
}

fn write_extended(out: &mut Vec<u8>, mut extra: usize) {
    while extra >= 255 {
        out.push(0xFF);
        extra -= 255;
    }
    out.push(extra as u8);
}

fn write_token(out: &mut Vec<u8>, literal_len: usize, match_nibble: u8) {
    let literal_nibble = literal_len.min(15) as u8;
    out.push((literal_nibble << 4) | match_nibble);
    if literal_len >= 15 {
        write_extended(out, literal_len - 15);
    }
}

/// Compresses `input` into an LZ4-style token stream.
///
/// The result may be larger than the input for high-entropy data; callers
/// should use [`encode_block_frame`], which applies the incompressibility
/// fallback. This function itself never fails for an in-bounds slice.
#[must_use]
pub fn compress(input: &[u8]) -> Vec<u8> {
    if input.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(input.len() / 2 + 16);
    let mut table = [0_u32; HASH_SIZE];
    let mut anchor = 0_usize;
    let mut cursor = 0_usize;

    while cursor + MIN_MATCH <= input.len() {
        let sequence = read_u32_at(input, cursor);
        let slot = hash_sequence(sequence);
        let previous = table[slot] as usize;
        table[slot] = (cursor + 1) as u32;

        if previous != 0 {
            let source = previous - 1;
            let distance = cursor - source;
            if distance <= WINDOW_SIZE {
                let mut match_len = 0_usize;
                while cursor + match_len < input.len()
                    && input[source + match_len] == input[cursor + match_len]
                {
                    match_len += 1;
                }
                if match_len >= MIN_MATCH {
                    let literal_len = cursor - anchor;
                    let match_minus_4 = match_len - MIN_MATCH;
                    write_token(&mut out, literal_len, match_minus_4.min(15) as u8);
                    out.extend_from_slice(&input[anchor..cursor]);
                    out.extend_from_slice(&(distance as u16).to_le_bytes());
                    if match_minus_4 >= 15 {
                        write_extended(&mut out, match_minus_4 - 15);
                    }

                    let end = cursor + match_len;
                    for position in (cursor + 1)..end {
                        if position + MIN_MATCH <= input.len() {
                            let value = read_u32_at(input, position);
                            table[hash_sequence(value)] = (position + 1) as u32;
                        }
                    }
                    cursor = end;
                    anchor = end;
                    continue;
                }
            }
        }
        cursor += 1;
    }

    write_token(&mut out, input.len() - anchor, 0);
    out.extend_from_slice(&input[anchor..]);
    out
}

fn read_extended(input: &[u8], cursor: &mut usize, initial: usize) -> Result<usize> {
    let mut length = initial;
    loop {
        let byte = *input
            .get(*cursor)
            .ok_or_else(|| corruption("truncated extended length"))?;
        *cursor += 1;
        length = length
            .checked_add(usize::from(byte))
            .ok_or_else(|| corruption("extended length overflow"))?;
        if byte != 0xFF {
            return Ok(length);
        }
    }
}

/// Decompresses an LZ4-style token stream to exactly `expected_len` bytes.
///
/// Every token, literal run, and back-reference is bounds-checked. Zero or
/// out-of-range offsets, truncated streams, oversized outputs, and trailing
/// bytes all return [`StorageError::Corruption`]. Overlapping copies
/// (`offset < match_len`) are expanded one byte at a time, which makes RLE
/// patterns safe without any `unsafe` code.
pub fn decompress(input: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    if expected_len > MAX_BLOCK_BYTES {
        return Err(corruption("decompressed block exceeds maximum size"));
    }
    let mut out = Vec::with_capacity(expected_len);
    let mut cursor = 0_usize;

    while cursor < input.len() {
        let token = input[cursor];
        cursor += 1;
        let literal_len = usize::from(token >> 4);
        let literal_len = if literal_len == 15 {
            read_extended(input, &mut cursor, 15)?
        } else {
            literal_len
        };
        let literal_end = cursor
            .checked_add(literal_len)
            .ok_or_else(|| corruption("literal length overflow"))?;
        if literal_end > input.len() {
            return Err(corruption("literal run exceeds input"));
        }
        let out_end = out
            .len()
            .checked_add(literal_len)
            .ok_or_else(|| corruption("literal length overflow"))?;
        if out_end > expected_len {
            return Err(corruption("literal run exceeds expected length"));
        }
        out.extend_from_slice(&input[cursor..literal_end]);
        cursor = literal_end;

        if cursor == input.len() {
            break;
        }
        if cursor + 2 > input.len() {
            return Err(corruption("truncated match offset"));
        }
        let offset = usize::from(u16::from_le_bytes([input[cursor], input[cursor + 1]]));
        cursor += 2;
        if offset == 0 || offset > out.len() {
            return Err(corruption("invalid back-reference offset"));
        }
        let match_nibble = usize::from(token & 0x0F);
        let match_len = MIN_MATCH
            + if match_nibble == 15 {
                read_extended(input, &mut cursor, 15)?
            } else {
                match_nibble
            };
        let out_end = out
            .len()
            .checked_add(match_len)
            .ok_or_else(|| corruption("match length overflow"))?;
        if out_end > expected_len {
            return Err(corruption("match run exceeds expected length"));
        }
        for _ in 0..match_len {
            let byte = out[out.len() - offset];
            out.push(byte);
        }
    }

    if cursor != input.len() {
        return Err(corruption("trailing compressed bytes"));
    }
    if out.len() != expected_len {
        return Err(corruption("decompressed length mismatch"));
    }
    Ok(out)
}

/// Default minimum saving before a compressed frame is kept: 1/8 = 12.5%.
pub const MIN_SAVINGS_NUMERATOR: u32 = 1;
/// Denominator paired with [`MIN_SAVINGS_NUMERATOR`].
pub const MIN_SAVINGS_DENOMINATOR: u32 = 8;

/// Returns `true` when the framed compressed block saves more than
/// `numerator / denominator` versus storing the raw block in a frame.
#[must_use]
pub fn compression_is_worthwhile_with(
    raw_len: usize,
    compressed_len: usize,
    numerator: u32,
    denominator: u32,
) -> bool {
    if denominator == 0 || numerator >= denominator {
        return false;
    }
    let raw_total = raw_len.saturating_add(BLOCK_FRAME_OVERHEAD);
    let compressed_total = compressed_len.saturating_add(BLOCK_FRAME_OVERHEAD);
    (compressed_total as u128) * u128::from(denominator)
        < (raw_total as u128) * u128::from(denominator - numerator)
}

/// Returns `true` when the framed compressed block saves at least the default
/// 12.5% versus storing the raw block in a frame.
#[must_use]
pub fn compression_is_worthwhile(raw_len: usize, compressed_len: usize) -> bool {
    compression_is_worthwhile_with(
        raw_len,
        compressed_len,
        MIN_SAVINGS_NUMERATOR,
        MIN_SAVINGS_DENOMINATOR,
    )
}

/// Frames one raw SSTable block with a caller-supplied savings threshold.
///
/// Returns the framed bytes and the codec actually used.
pub fn encode_block_frame_with_savings(
    raw: &[u8],
    requested: CompressionCodec,
    numerator: u32,
    denominator: u32,
) -> Result<(Vec<u8>, CompressionCodec)> {
    if raw.len() > MAX_BLOCK_BYTES {
        return Err(StorageError::Overflow);
    }
    let length = u32::try_from(raw.len()).map_err(|_| StorageError::Overflow)?;
    let mut chosen = CompressionCodec::None;
    let mut payload: &[u8] = raw;
    let compressed;
    if requested == CompressionCodec::Lz4Fast {
        compressed = compress(raw);
        if compression_is_worthwhile_with(raw.len(), compressed.len(), numerator, denominator) {
            chosen = CompressionCodec::Lz4Fast;
            payload = &compressed;
        }
    }
    let mut frame = Vec::with_capacity(BLOCK_FRAME_OVERHEAD + payload.len());
    frame.push(chosen.code());
    frame.extend_from_slice(&length.to_le_bytes());
    frame.extend_from_slice(payload);
    let checksum = crc32(&frame);
    frame.extend_from_slice(&checksum.to_le_bytes());
    Ok((frame, chosen))
}

/// Frames one raw SSTable block, automatically falling back to
/// [`CompressionCodec::None`] when compression does not save at least 12.5%.
///
/// Returns the framed bytes and the codec actually used.
pub fn encode_block_frame(
    raw: &[u8],
    requested: CompressionCodec,
) -> Result<(Vec<u8>, CompressionCodec)> {
    encode_block_frame_with_savings(
        raw,
        requested,
        MIN_SAVINGS_NUMERATOR,
        MIN_SAVINGS_DENOMINATOR,
    )
}

/// Validates and decodes one CRC-protected block frame back to raw bytes.
///
/// The CRC is checked before any decompression. Decoded data is guaranteed to
/// be at most [`MAX_BLOCK_BYTES`] bytes and to match the declared length.
pub fn decode_block_frame(frame: &[u8]) -> Result<Vec<u8>> {
    if frame.len() < BLOCK_FRAME_OVERHEAD {
        return Err(corruption("block frame too short"));
    }
    let checksum_at = frame.len() - BLOCK_FRAME_CRC_SIZE;
    if crc32(&frame[..checksum_at]) != read_u32_at(frame, checksum_at) {
        return Err(corruption("block frame CRC32 mismatch"));
    }
    let codec =
        CompressionCodec::from_code(frame[0]).ok_or_else(|| corruption("unknown block codec"))?;
    let expected_len = read_u32_at(frame, 1) as usize;
    if expected_len == 0 || expected_len > MAX_BLOCK_BYTES {
        return Err(corruption("invalid uncompressed length"));
    }
    let payload = &frame[BLOCK_FRAME_HEADER_SIZE..checksum_at];
    match codec {
        CompressionCodec::None => {
            if payload.len() != expected_len {
                return Err(corruption("raw block length mismatch"));
            }
            Ok(payload.to_vec())
        }
        CompressionCodec::Lz4Fast => decompress(payload, expected_len),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reseal(frame: &mut [u8]) {
        let at = frame.len() - 4;
        let checksum = crc32(&frame[..at]);
        frame[at..].copy_from_slice(&checksum.to_le_bytes());
    }

    fn pseudo_random(len: usize) -> Vec<u8> {
        let mut state = 0x1234_5678_9ABC_DEF0_u64;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.push((state >> 33) as u8);
        }
        out
    }

    #[test]
    fn empty_and_tiny_inputs_round_trip() -> Result<()> {
        assert_eq!(decompress(&compress(&[]), 0)?, Vec::<u8>::new());
        let (frame, codec) = encode_block_frame(&[], CompressionCodec::Lz4Fast)?;
        assert_eq!(codec, CompressionCodec::None);
        assert!(decode_block_frame(&frame).is_err()); // empty blocks are never framed
        for len in 1..=32_usize {
            let raw: Vec<u8> = (0..len).map(|index| (index % 7) as u8).collect();
            let (frame, _) = encode_block_frame(&raw, CompressionCodec::Lz4Fast)?;
            assert_eq!(decode_block_frame(&frame)?, raw, "len {len}");
        }
        Ok(())
    }

    #[test]
    fn repetitive_block_compresses_substantially() -> Result<()> {
        let mut raw = Vec::new();
        for index in 0..256_u32 {
            raw.extend_from_slice(format!("key:{index:04}=value-{index:04}\n").as_bytes());
        }
        let (frame, codec) = encode_block_frame(&raw, CompressionCodec::Lz4Fast)?;
        assert_eq!(codec, CompressionCodec::Lz4Fast);
        assert!(
            frame.len() * 4 < raw.len() * 3,
            "compressed {} vs raw {}",
            frame.len(),
            raw.len()
        );
        assert_eq!(decode_block_frame(&frame)?, raw);
        Ok(())
    }

    #[test]
    fn overlapping_rle_matches_round_trip() -> Result<()> {
        for byte in [0_u8, 0x41, 0xFF] {
            for len in [5_usize, 9, 64, 1000] {
                let raw = vec![byte; len];
                let (frame, codec) = encode_block_frame(&raw, CompressionCodec::Lz4Fast)?;
                if len >= 64 {
                    assert_eq!(codec, CompressionCodec::Lz4Fast, "len {len}");
                }
                assert_eq!(decode_block_frame(&frame)?, raw);
            }
        }
        // Explicit decoder-level RLE streams with offsets 1, 2, and 3.
        for offset in [1_u16, 2, 3] {
            let mut stream = vec![0xF0, 0x00]; // 15 literals nibble + 0 match nibble
            stream.extend_from_slice(&[7_u8; 15]); // exactly 15 literals
            stream.extend_from_slice(&offset.to_le_bytes());
            stream.push(0x00); // match nibble 0 => match length 4
            let decoded = decompress(&stream, 19)?;
            assert_eq!(decoded, vec![7_u8; 19], "offset {offset}");
        }
        Ok(())
    }

    #[test]
    fn incompressible_payload_falls_back_without_expansion() -> Result<()> {
        let raw = pseudo_random(4096);
        let (frame, codec) = encode_block_frame(&raw, CompressionCodec::Lz4Fast)?;
        assert_eq!(codec, CompressionCodec::None);
        assert_eq!(frame.len(), raw.len() + BLOCK_FRAME_OVERHEAD);
        assert_eq!(decode_block_frame(&frame)?, raw);

        let (tiny, codec) = encode_block_frame(b"abc", CompressionCodec::Lz4Fast)?;
        assert_eq!(codec, CompressionCodec::None);
        assert_eq!(tiny.len(), 3 + BLOCK_FRAME_OVERHEAD);
        Ok(())
    }

    #[test]
    fn configurable_savings_threshold_is_honoured() -> Result<()> {
        let half = pseudo_random(256);
        let mut raw = half.clone();
        raw.extend_from_slice(&half); // one 256-byte back-reference (~50% savings)
        let tight = encode_block_frame_with_savings(&raw, CompressionCodec::Lz4Fast, 9, 10)?;
        assert_eq!(
            tight.1,
            CompressionCodec::None,
            "90% savings is unattainable"
        );
        let loose = encode_block_frame_with_savings(&raw, CompressionCodec::Lz4Fast, 1, 100)?;
        assert_eq!(loose.1, CompressionCodec::Lz4Fast);
        assert_eq!(decode_block_frame(&loose.0)?, raw);
        assert!(!compression_is_worthwhile_with(100, 90, 0, 0));
        Ok(())
    }

    #[test]
    fn forced_none_codec_round_trips_compressible_data() -> Result<()> {
        let raw = vec![b'x'; 2048];
        let (frame, codec) = encode_block_frame(&raw, CompressionCodec::None)?;
        assert_eq!(codec, CompressionCodec::None);
        assert_eq!(decode_block_frame(&frame)?, raw);
        Ok(())
    }

    #[test]
    fn adversarial_streams_return_corruption() {
        let corrupt = |bytes: &[u8], expected: usize| -> bool {
            matches!(
                decompress(bytes, expected),
                Err(StorageError::Corruption { .. })
            )
        };
        // Zero back-reference offset.
        assert!(corrupt(&[0x10, b'a', 0, 0], 20));
        // Back-reference offset larger than the produced output.
        assert!(corrupt(&[0x10, b'a', 0xFF, 0xFF], 20));
        // Truncated literal run (token claims one literal, none supplied).
        assert!(corrupt(&[0x10], 20));
        // Truncated extended literal length.
        assert!(corrupt(&[0xF0, 0xFF], 20));
        // Match length extension truncated.
        assert!(corrupt(&[0x10, b'a', 1, 0, 0x0F, 0xFF], 20));
        // Output cap exceeded by literals.
        assert!(corrupt(&[0x10, b'a', 0, 0], MAX_BLOCK_BYTES + 1));
        // Declared length smaller than actual literals.
        assert!(corrupt(&[0x20, b'a', b'b'], 1));
    }

    #[test]
    fn adversarial_frames_return_corruption() -> Result<()> {
        let raw = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (mut frame, _) = encode_block_frame(raw, CompressionCodec::Lz4Fast)?;
        let flip = |frame: &[u8]| -> bool {
            matches!(
                decode_block_frame(frame),
                Err(StorageError::Corruption { .. })
            )
        };
        // Flipped CRC trailer byte.
        let mut bad = frame.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0x01;
        assert!(flip(&bad));
        // Unknown codec byte (with a repaired CRC).
        let mut bad = frame.clone();
        bad[0] = 0x7F;
        reseal(&mut bad);
        assert!(flip(&bad));
        // Oversized declared length (with a repaired CRC).
        let mut bad = frame.clone();
        bad[1..5].copy_from_slice(&(MAX_BLOCK_BYTES as u32 + 1).to_le_bytes());
        reseal(&mut bad);
        assert!(flip(&bad));
        // Raw frame with mismatched declared length.
        let (mut raw_frame, _) = encode_block_frame(raw, CompressionCodec::None)?;
        raw_frame[1..5].copy_from_slice(&8_u32.to_le_bytes());
        reseal(&mut raw_frame);
        assert!(flip(&raw_frame));
        // Truncated frame.
        frame.truncate(4);
        assert!(flip(&frame));
        Ok(())
    }
}
