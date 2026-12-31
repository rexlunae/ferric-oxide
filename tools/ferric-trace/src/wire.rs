//! Byte-order conversions at the tool's word boundaries.
//!
//! Kernel trace records, crash dumps and profile sample files are streams of 64-bit words
//! stored little-endian; OTLP trace and span ids are big-endian 64-bit halves. `simple_endian`
//! owns the byte order: `ferric_trace::record` decodes whole records, and these helpers convert
//! single words at the tool's remaining byte boundaries.

use simple_endian::{BigEndian, FromSlice, LittleEndian};

const WORD_BYTES: usize = size_of::<u64>();

/// A trace word's little-endian bytes.
pub(crate) fn le_bytes(word: u64) -> [u8; WORD_BYTES] {
    fixed(LittleEndian::from(word))
}

/// Reads a little-endian trace word from the start of `bytes`.
///
/// # Panics
///
/// Panics when `bytes` is shorter than a word.
pub(crate) fn le_word(bytes: &[u8]) -> u64 {
    LittleEndian::<u64>::read_from_slice(bytes)
        .expect("a trace word is eight little-endian bytes")
        .to_native()
}

/// The big-endian bytes of an OTLP trace-id half or span id.
pub(crate) fn be_bytes(word: u64) -> [u8; WORD_BYTES] {
    fixed(BigEndian::from(word))
}

/// Reads a big-endian word from the start of `bytes`.
///
/// # Panics
///
/// Panics when `bytes` is shorter than a word.
#[cfg(test)]
pub(crate) fn be_word(bytes: &[u8]) -> u64 {
    BigEndian::<u64>::read_from_slice(bytes)
        .expect("a big-endian word is eight bytes")
        .to_native()
}

/// Encodes one fixed-width word with its wrapper's byte order.
fn fixed<T: FromSlice>(value: T) -> [u8; WORD_BYTES] {
    let mut bytes = Vec::with_capacity(WORD_BYTES);
    value
        .write_to_extend(&mut bytes)
        .expect("a u64 writes its eight bytes");
    bytes.try_into().expect("a u64 writes its eight bytes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_words_have_literal_little_endian_bytes() {
        let fixture = [0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11];
        assert_eq!(le_bytes(0x1122_3344_5566_7788), fixture);
        assert_eq!(le_word(&fixture), 0x1122_3344_5566_7788);
        assert_eq!(
            le_bytes(1),
            [0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
        );
        assert_eq!(le_word(&le_bytes(0)), 0);
    }

    #[test]
    fn otlp_ids_have_literal_big_endian_bytes() {
        let fixture = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        assert_eq!(be_bytes(0x1122_3344_5566_7788), fixture);
        assert_eq!(be_word(&fixture), 0x1122_3344_5566_7788);
        assert_eq!(
            be_bytes(1),
            [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01]
        );
    }
}
