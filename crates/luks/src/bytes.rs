//! C-string fields and big-endian single-value helpers for the binary headers.
//!
//! Whole header records are decoded through [`crate::wire`]'s `Endianize` records; the
//! standalone `u16` helper here reads the version field before a header is parsed in full.

use alloc::string::String;

use simple_endian::{BigEndian, FromSlice};

/// The big-endian `u16` at `offset`, or `None` when `buf` is too short.
pub(crate) fn be16(buf: &[u8], offset: usize) -> Option<u16> {
    BigEndian::<u16>::read_from_slice(buf.get(offset..)?)
        .ok()
        .map(|value| value.to_native())
}

/// The NUL-terminated ASCII string filling `field`, or `None` when the field has no terminator
/// or holds non-ASCII bytes.
pub(crate) fn c_string(field: &[u8]) -> Option<String> {
    let end = field.iter().position(|&b| b == 0)?;
    let text = &field[..end];
    text.is_ascii()
        .then(|| text.iter().map(|&b| char::from(b)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_decode() {
        let buf = [0x12, 0x34, b'h', b'i', 0, 0xff];
        assert_eq!(be16(&buf, 0), Some(0x1234));
        assert_eq!(be16(&buf, 5), None);
        assert_eq!(c_string(b"hi\0\xff").as_deref(), Some("hi"));
        // No terminator inside the field.
        assert_eq!(c_string(b"hi"), None);
        // Not ASCII.
        assert_eq!(c_string(&[0xff, 0]), None);
    }
}
