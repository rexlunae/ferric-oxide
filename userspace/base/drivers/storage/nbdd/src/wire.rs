//! Endian-safe wire records for the NBD protocol.
//!
//! The fixed newstyle handshake words and the transmission request and reply
//! headers are big-endian on the wire. Each fixed header is defined once as a
//! native struct with `#[derive(Endianize)]` and `#[endian(be)]`; the generated
//! packed `*Wire` layout carries the big-endian fields and is encoded or decoded
//! at the socket boundary. Standalone handshake words use `BigEndian` directly.
//!
//! <https://github.com/NetworkBlockDevice/nbd/blob/master/doc/proto.md>

use std::mem::{align_of, offset_of, size_of};

use simple_endian::{BigEndian, Endianize, FromSlice};

use crate::spec::NBD_REQUEST_MAGIC;

/// The width in bytes of an NBD transmission request header.
pub(crate) const NBD_REQUEST_BYTES: usize = 28;

/// The width in bytes of an NBD simple reply header.
pub(crate) const NBD_SIMPLE_REPLY_BYTES: usize = 16;

/// An NBD transmission request header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Endianize)]
#[endian(be)]
#[wire_repr(C, packed)]
#[wire_derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct NbdRequest {
    /// The request magic, [`NBD_REQUEST_MAGIC`].
    magic: u32,
    /// Command flags from `NBD_CMD_FLAG_*`.
    flags: u16,
    /// Command type from `NBD_CMD_*`.
    type_: u16,
    /// Opaque cookie echoed in the reply.
    cookie: u64,
    /// Byte offset of the transfer in the export.
    offset: u64,
    /// Byte length of the transfer.
    length: u32,
}

const _: () = {
    assert!(size_of::<NbdRequestWire>() == NBD_REQUEST_BYTES);
    assert!(align_of::<NbdRequestWire>() == 1);
    assert!(offset_of!(NbdRequestWire, magic) == 0);
    assert!(offset_of!(NbdRequestWire, flags) == 4);
    assert!(offset_of!(NbdRequestWire, type_) == 6);
    assert!(offset_of!(NbdRequestWire, cookie) == 8);
    assert!(offset_of!(NbdRequestWire, offset) == 16);
    assert!(offset_of!(NbdRequestWire, length) == 24);
};

impl NbdRequest {
    /// Builds the request header for `type_` with `flags` covering `length` bytes at `offset`.
    pub(crate) fn new(flags: u16, type_: u16, cookie: u64, offset: u64, length: u32) -> Self {
        Self {
            magic: NBD_REQUEST_MAGIC,
            flags,
            type_,
            cookie,
            offset,
            length,
        }
    }

    /// The header's big-endian wire bytes.
    pub(crate) fn bytes(&self) -> [u8; NBD_REQUEST_BYTES] {
        let wire = NbdRequestWire::from(*self);
        let mut bytes = [0; NBD_REQUEST_BYTES];
        put_field(&mut bytes, offset_of!(NbdRequestWire, magic), wire.magic);
        put_field(&mut bytes, offset_of!(NbdRequestWire, flags), wire.flags);
        put_field(&mut bytes, offset_of!(NbdRequestWire, type_), wire.type_);
        put_field(&mut bytes, offset_of!(NbdRequestWire, cookie), wire.cookie);
        put_field(&mut bytes, offset_of!(NbdRequestWire, offset), wire.offset);
        put_field(&mut bytes, offset_of!(NbdRequestWire, length), wire.length);
        bytes
    }
}

/// An NBD simple reply header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Endianize)]
#[endian(be)]
#[wire_repr(C, packed)]
#[wire_derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct NbdSimpleReply {
    /// The reply magic, `NBD_SIMPLE_REPLY_MAGIC`.
    pub(crate) magic: u32,
    /// Protocol error code from `NBD_E*`; zero on success.
    pub(crate) error: u32,
    /// The cookie copied from the request header.
    pub(crate) cookie: u64,
}

const _: () = {
    assert!(size_of::<NbdSimpleReplyWire>() == NBD_SIMPLE_REPLY_BYTES);
    assert!(align_of::<NbdSimpleReplyWire>() == 1);
    assert!(offset_of!(NbdSimpleReplyWire, magic) == 0);
    assert!(offset_of!(NbdSimpleReplyWire, error) == 4);
    assert!(offset_of!(NbdSimpleReplyWire, cookie) == 8);
};

impl NbdSimpleReply {
    /// Reads the reply header from its big-endian wire bytes.
    pub(crate) fn from_bytes(bytes: &[u8; NBD_SIMPLE_REPLY_BYTES]) -> Self {
        let wire = NbdSimpleReplyWire {
            magic: read_field(bytes, offset_of!(NbdSimpleReplyWire, magic)),
            error: read_field(bytes, offset_of!(NbdSimpleReplyWire, error)),
            cookie: read_field(bytes, offset_of!(NbdSimpleReplyWire, cookie)),
        };
        Self::from(wire)
    }
}

/// Decodes a big-endian `u16` from its wire bytes.
pub(crate) fn decode_be_u16(bytes: [u8; 2]) -> u16 {
    BigEndian::<u16>::read_from_slice(&bytes)
        .expect("two bytes hold a big-endian u16")
        .to_native()
}

/// Encodes a `u32` in its big-endian wire bytes.
pub(crate) fn encode_be_u32(value: u32) -> [u8; 4] {
    let mut bytes = [0; 4];
    put_field(&mut bytes, 0, BigEndian::<u32>::from(value));
    bytes
}

/// Decodes a big-endian `u64` from its wire bytes.
pub(crate) fn decode_be_u64(bytes: [u8; 8]) -> u64 {
    BigEndian::<u64>::read_from_slice(&bytes)
        .expect("eight bytes hold a big-endian u64")
        .to_native()
}

/// Reads one endian-wrapped field at `offset` in `bytes`.
fn read_field<T: FromSlice>(bytes: &[u8], offset: usize) -> T {
    T::read_from_slice(
        bytes
            .get(offset..)
            .expect("a wire field starts inside its fixed-size record"),
    )
    .expect("a wire field fits its fixed-size record")
}

/// Writes one endian-wrapped field at `offset` in `bytes`.
fn put_field<T: FromSlice>(bytes: &mut [u8], offset: usize, value: T) {
    let mut sink = SliceSink {
        bytes: bytes
            .get_mut(offset..)
            .expect("a wire field starts inside its fixed-size record"),
        written: 0,
    };
    value
        .write_to_extend(&mut sink)
        .expect("a wire field fits its fixed-size record");
    assert_eq!(
        sink.written,
        size_of::<T>(),
        "a wire field writes its whole fixed width"
    );
}

/// Collects a wire field's bytes into a fixed record.
struct SliceSink<'a> {
    bytes: &'a mut [u8],
    written: usize,
}

impl Extend<u8> for SliceSink<'_> {
    fn extend<T: IntoIterator<Item = u8>>(&mut self, iter: T) {
        for byte in iter {
            self.bytes[self.written] = byte;
            self.written += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{
        NBD_FLAG_C_FIXED_NEWSTYLE, NBD_FLAG_C_NO_ZEROES, NBD_FLAG_FIXED_NEWSTYLE,
        NBD_FLAG_NO_ZEROES, NBD_SIMPLE_REPLY_MAGIC,
    };

    /// A 28-byte request header with every field in big-endian order.
    #[rustfmt::skip]
    const REQUEST_FIXTURE: [u8; NBD_REQUEST_BYTES] = [
        0x25, 0x60, 0x95, 0x13, // magic
        0x01, 0x02, // flags
        0x03, 0x04, // type
        0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, // cookie
        0x0d, 0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, // offset
        0x15, 0x16, 0x17, 0x18, // length
    ];

    #[test]
    fn request_header_has_literal_big_endian_bytes() {
        let request = NbdRequest::new(
            0x0102,
            0x0304,
            0x0506_0708_090a_0b0c,
            0x0d0e_0f10_1112_1314,
            0x1516_1718,
        );
        assert_eq!(request.bytes(), REQUEST_FIXTURE);
    }

    /// A 16-byte simple reply header in big-endian order.
    #[rustfmt::skip]
    const REPLY_FIXTURE: [u8; NBD_SIMPLE_REPLY_BYTES] = [
        0x67, 0x44, 0x66, 0x98, // magic
        0x00, 0x00, 0x00, 0x05, // error
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, // cookie
    ];

    #[test]
    fn simple_reply_parses_literal_big_endian_bytes() {
        let reply = NbdSimpleReply::from_bytes(&REPLY_FIXTURE);
        assert_eq!(reply.magic, NBD_SIMPLE_REPLY_MAGIC);
        assert_eq!(reply.error, 5);
        assert_eq!(reply.cookie, 0x1122_3344_5566_7788);
    }

    #[test]
    fn handshake_words_use_literal_big_endian_bytes() {
        assert_eq!(decode_be_u16([0x12, 0x34]), 0x1234);
        assert_eq!(
            decode_be_u16([0x00, 0x03]),
            NBD_FLAG_FIXED_NEWSTYLE | NBD_FLAG_NO_ZEROES
        );
        assert_eq!(
            encode_be_u32(NBD_FLAG_C_FIXED_NEWSTYLE | NBD_FLAG_C_NO_ZEROES),
            [0x00, 0x00, 0x00, 0x03]
        );
        assert_eq!(encode_be_u32(0x1234_5678), [0x12, 0x34, 0x56, 0x78]);
        assert_eq!(
            decode_be_u64([0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]),
            0x0102_0304_0506_0708
        );
    }
}
