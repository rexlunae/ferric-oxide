//! Endian-safe wire records for the UDS scheme's message buffers.
//!
//! The scheme carries lengths, credentials, control-message headers and socket-option
//! values as little-endian words. Each fixed layout is a `simple_endian` [`Endianize`]
//! record read and written through its `FromSlice` codec, so byte order lives in the
//! type rather than in manual conversions.
//!
//! Redox targets are 64-bit, so a native `usize` word in the scheme ABI is exactly eight
//! bytes; the compile-time assertions below reject any other width. `simple_endian` 0.4
//! covers unsigned integer fields only, so signed ABI words are stored in the record as
//! same-width `u32` fields carrying the two's-complement bit pattern.

use std::mem::{offset_of, size_of};

use simple_endian::{Endianize, FromSlice};

/// The width in bytes of a little-endian `usize` word in a UDS message buffer.
pub(super) const USIZE_WIRE_BYTES: usize = size_of::<usize>();

const _: () = assert!(USIZE_WIRE_BYTES == size_of::<u64>());

/// The width in bytes of a little-endian `i32` word in a UDS message buffer.
pub(super) const I32_WIRE_BYTES: usize = size_of::<i32>();

/// One little-endian `i32` socket-option value.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
pub(super) struct SockoptValue {
    value: u32,
}

const _: () = assert!(size_of::<SockoptValueWire>() == I32_WIRE_BYTES);

impl SockoptValue {
    /// The wire value for `value`.
    pub(super) fn new(value: i32) -> Self {
        Self {
            value: value as u32,
        }
    }

    /// Reads a value from the start of `bytes`, or `None` when `bytes` is too short.
    pub(super) fn read(bytes: &[u8]) -> Option<Self> {
        let wire = SockoptValueWire {
            value: read_field(bytes, offset_of!(SockoptValueWire, value))?,
        };
        Some(Self::from(wire))
    }

    /// Writes the value's little-endian bytes to the start of `bytes`.
    pub(super) fn write(self, bytes: &mut [u8]) {
        assert!(
            bytes.len() >= I32_WIRE_BYTES,
            "a socket-option value fits its buffer"
        );
        let wire = SockoptValueWire::from(self);
        put_field(bytes, offset_of!(SockoptValueWire, value), wire.value);
    }

    /// The value's little-endian bytes.
    pub(super) fn to_bytes(self) -> [u8; I32_WIRE_BYTES] {
        let mut bytes = [0; I32_WIRE_BYTES];
        self.write(&mut bytes);
        bytes
    }

    /// The native value.
    pub(super) fn value(self) -> i32 {
        self.value as i32
    }
}

/// One little-endian `usize` word in a UDS message buffer.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
pub(super) struct UsizeWord {
    value: u64,
}

const _: () = assert!(size_of::<UsizeWordWire>() == USIZE_WIRE_BYTES);

impl UsizeWord {
    /// The wire word for `value`.
    pub(super) fn new(value: usize) -> Self {
        Self {
            value: value as u64,
        }
    }

    /// Reads a word from the start of `bytes`, or `None` when `bytes` is too short.
    pub(super) fn read(bytes: &[u8]) -> Option<Self> {
        let wire = UsizeWordWire {
            value: read_field(bytes, offset_of!(UsizeWordWire, value))?,
        };
        Some(Self::from(wire))
    }

    /// Writes the word's little-endian bytes to the start of `bytes`.
    pub(super) fn write(self, bytes: &mut [u8]) {
        assert!(
            bytes.len() >= USIZE_WIRE_BYTES,
            "a usize wire word fits its buffer"
        );
        let wire = UsizeWordWire::from(self);
        put_field(bytes, offset_of!(UsizeWordWire, value), wire.value);
    }

    /// The word's little-endian bytes.
    pub(super) fn to_bytes(self) -> [u8; USIZE_WIRE_BYTES] {
        let mut bytes = [0; USIZE_WIRE_BYTES];
        self.write(&mut bytes);
        bytes
    }

    /// The native word.
    pub(super) fn value(self) -> usize {
        self.value as usize
    }
}

/// One little-endian `u64` connection token.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
pub(super) struct SocketToken {
    value: u64,
}

/// The width in bytes of a [`SocketToken`].
pub(super) const SOCKET_TOKEN_BYTES: usize = size_of::<u64>();

const _: () = assert!(size_of::<SocketTokenWire>() == SOCKET_TOKEN_BYTES);

impl SocketToken {
    /// The wire token for `value`.
    pub(super) fn new(value: u64) -> Self {
        Self { value }
    }

    /// Reads a token from the start of `bytes`, or `None` when `bytes` is too short.
    pub(super) fn read(bytes: &[u8]) -> Option<Self> {
        let wire = SocketTokenWire {
            value: read_field(bytes, offset_of!(SocketTokenWire, value))?,
        };
        Some(Self::from(wire))
    }

    /// Writes the token's little-endian bytes to the start of `bytes`.
    pub(super) fn write(self, bytes: &mut [u8]) {
        assert!(
            bytes.len() >= SOCKET_TOKEN_BYTES,
            "a socket token fits its buffer"
        );
        let wire = SocketTokenWire::from(self);
        put_field(bytes, offset_of!(SocketTokenWire, value), wire.value);
    }

    /// The token's little-endian bytes.
    pub(super) fn to_bytes(self) -> [u8; SOCKET_TOKEN_BYTES] {
        let mut bytes = [0; SOCKET_TOKEN_BYTES];
        self.write(&mut bytes);
        bytes
    }

    /// The native token.
    pub(super) fn value(self) -> u64 {
        self.value
    }
}

/// A little-endian control-message header: level, type and data length.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
pub(super) struct CmsgHeader {
    level: u32,
    c_type: u32,
    data_len: u64,
}

/// The width in bytes of a [`CmsgHeader`].
pub(super) const CMSG_HEADER_BYTES: usize = 2 * I32_WIRE_BYTES + USIZE_WIRE_BYTES;

const _: () = {
    assert!(size_of::<CmsgHeaderWire>() == CMSG_HEADER_BYTES);
    assert!(size_of::<CmsgHeaderWire>() == 2 * size_of::<i32>() + size_of::<u64>());
};

impl CmsgHeader {
    /// The header for a control message of `data_len` bytes.
    pub(super) fn new(level: i32, c_type: i32, data_len: usize) -> Self {
        Self {
            level: level as u32,
            c_type: c_type as u32,
            data_len: data_len as u64,
        }
    }

    /// Reads a header from the start of `bytes`, or `None` when `bytes` is too short.
    pub(super) fn read(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.get(..size_of::<CmsgHeaderWire>())?;
        let wire = CmsgHeaderWire {
            level: read_field(bytes, offset_of!(CmsgHeaderWire, level))?,
            c_type: read_field(bytes, offset_of!(CmsgHeaderWire, c_type))?,
            data_len: read_field(bytes, offset_of!(CmsgHeaderWire, data_len))?,
        };
        Some(Self::from(wire))
    }

    /// Writes the header's little-endian bytes to the start of `bytes`.
    pub(super) fn write(self, bytes: &mut [u8]) {
        assert!(
            bytes.len() >= CMSG_HEADER_BYTES,
            "a control-message header fits its buffer"
        );
        let wire = CmsgHeaderWire::from(self);
        put_field(bytes, offset_of!(CmsgHeaderWire, level), wire.level);
        put_field(bytes, offset_of!(CmsgHeaderWire, c_type), wire.c_type);
        put_field(bytes, offset_of!(CmsgHeaderWire, data_len), wire.data_len);
    }

    /// The header's little-endian bytes (tests only).
    #[cfg(test)]
    fn bytes(self) -> [u8; CMSG_HEADER_BYTES] {
        let mut bytes = [0; CMSG_HEADER_BYTES];
        self.write(&mut bytes);
        bytes
    }

    /// The control-message level.
    pub(super) fn level(self) -> i32 {
        self.level as i32
    }

    /// The control-message type.
    pub(super) fn c_type(self) -> i32 {
        self.c_type as i32
    }

    /// The control-message data length.
    pub(super) fn data_len(self) -> usize {
        self.data_len as usize
    }
}

/// A little-endian `SCM_CREDENTIALS` payload: pid, uid and gid.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
pub(super) struct Credentials {
    pid: u32,
    uid: u32,
    gid: u32,
}

/// The width in bytes of a [`Credentials`] payload.
pub(super) const CREDENTIALS_BYTES: usize = 3 * I32_WIRE_BYTES;

const _: () = assert!(size_of::<CredentialsWire>() == CREDENTIALS_BYTES);

impl Credentials {
    /// The credentials for `pid`, `uid` and `gid`.
    pub(super) fn new(pid: i32, uid: i32, gid: i32) -> Self {
        Self {
            pid: pid as u32,
            uid: uid as u32,
            gid: gid as u32,
        }
    }

    /// Reads credentials from the start of `bytes`, or `None` when `bytes` is too short.
    #[cfg(test)]
    fn read(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.get(..size_of::<CredentialsWire>())?;
        let wire = CredentialsWire {
            pid: read_field(bytes, offset_of!(CredentialsWire, pid))?,
            uid: read_field(bytes, offset_of!(CredentialsWire, uid))?,
            gid: read_field(bytes, offset_of!(CredentialsWire, gid))?,
        };
        Some(Self::from(wire))
    }

    /// Writes the credentials' little-endian bytes to the start of `bytes`.
    pub(super) fn write(self, bytes: &mut [u8]) {
        assert!(
            bytes.len() >= CREDENTIALS_BYTES,
            "credentials fit their buffer"
        );
        let wire = CredentialsWire::from(self);
        put_field(bytes, offset_of!(CredentialsWire, pid), wire.pid);
        put_field(bytes, offset_of!(CredentialsWire, uid), wire.uid);
        put_field(bytes, offset_of!(CredentialsWire, gid), wire.gid);
    }

    /// The credentials' little-endian bytes.
    pub(super) fn to_bytes(self) -> [u8; CREDENTIALS_BYTES] {
        let mut bytes = [0; CREDENTIALS_BYTES];
        self.write(&mut bytes);
        bytes
    }
}

/// The three little-endian `usize` length words that open a `recvmsg` buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MsghdrHeader {
    /// Reserved space for the peer name, including its own length word.
    pub(super) name_len: usize,
    /// Reserved space for the payload.
    pub(super) iov_size: usize,
    /// Reserved space for control messages.
    pub(super) controllen: usize,
}

/// The little-endian wire layout of [`MsghdrHeader`].
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct MsghdrHeaderLayout {
    name_len: u64,
    iov_size: u64,
    controllen: u64,
}

/// The width in bytes of a [`MsghdrHeader`].
pub(super) const MSGHDR_HEADER_BYTES: usize = 3 * USIZE_WIRE_BYTES;

const _: () = assert!(size_of::<MsghdrHeaderLayoutWire>() == MSGHDR_HEADER_BYTES);

impl MsghdrHeader {
    /// Reads the header from the start of `bytes`, or `None` when `bytes` is too short.
    pub(super) fn read(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.get(..MSGHDR_HEADER_BYTES)?;
        let wire = MsghdrHeaderLayoutWire {
            name_len: read_field(bytes, offset_of!(MsghdrHeaderLayoutWire, name_len))?,
            iov_size: read_field(bytes, offset_of!(MsghdrHeaderLayoutWire, iov_size))?,
            controllen: read_field(bytes, offset_of!(MsghdrHeaderLayoutWire, controllen))?,
        };
        let layout = MsghdrHeaderLayout::from(wire);
        Some(Self {
            name_len: layout.name_len as usize,
            iov_size: layout.iov_size as usize,
            controllen: layout.controllen as usize,
        })
    }

    /// The header's little-endian wire bytes (tests only).
    #[cfg(test)]
    fn bytes(self) -> [u8; MSGHDR_HEADER_BYTES] {
        let wire = MsghdrHeaderLayoutWire::from(MsghdrHeaderLayout {
            name_len: self.name_len as u64,
            iov_size: self.iov_size as u64,
            controllen: self.controllen as u64,
        });
        let mut bytes = [0; MSGHDR_HEADER_BYTES];
        put_field(
            &mut bytes,
            offset_of!(MsghdrHeaderLayoutWire, name_len),
            wire.name_len,
        );
        put_field(
            &mut bytes,
            offset_of!(MsghdrHeaderLayoutWire, iov_size),
            wire.iov_size,
        );
        put_field(
            &mut bytes,
            offset_of!(MsghdrHeaderLayoutWire, controllen),
            wire.controllen,
        );
        bytes
    }
}

/// Reads one endian-wrapped field at `offset` in `bytes`.
fn read_field<T: FromSlice>(bytes: &[u8], offset: usize) -> Option<T> {
    T::read_from_slice(bytes.get(offset..)?).ok()
}

/// Writes one endian-wrapped field at `offset` in `bytes`.
fn put_field<T: FromSlice>(bytes: &mut [u8], offset: usize, value: T) {
    let mut sink = SliceSink {
        bytes: bytes
            .get_mut(offset..)
            .expect("a wire field fits its fixed-size record"),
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

    #[test]
    fn sockopt_value_has_literal_little_endian_bytes() {
        let value = SockoptValue::new(0x0102_0304);
        let fixture = [0x04, 0x03, 0x02, 0x01];
        assert_eq!(value.to_bytes(), fixture);
        assert_eq!(SockoptValue::read(&fixture), Some(value));
        assert_eq!(SockoptValue::read(&fixture[..fixture.len() - 1]), None);
        assert_eq!(
            SockoptValue::read(&fixture).map(SockoptValue::value),
            Some(0x0102_0304)
        );

        let mut out = [0; I32_WIRE_BYTES];
        SockoptValue::new(1).write(&mut out);
        assert_eq!(out, [0x01, 0x00, 0x00, 0x00]);
        assert_eq!(
            SockoptValue::new(212_992).to_bytes(),
            [0x00, 0x40, 0x03, 0x00]
        );
        assert_eq!(SockoptValue::new(-1).to_bytes(), [0xff; 4]);
        assert_eq!(
            SockoptValue::read(&[0xff; 4]).map(SockoptValue::value),
            Some(-1)
        );
    }

    #[test]
    fn usize_word_has_literal_little_endian_bytes() {
        let word = UsizeWord::new(0x0102_0304_0506_0708);
        let fixture = [0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01];
        assert_eq!(word.to_bytes(), fixture);
        assert_eq!(UsizeWord::read(&fixture), Some(word));
        assert_eq!(UsizeWord::read(&fixture[..fixture.len() - 1]), None);
        assert_eq!(
            UsizeWord::read(&fixture).map(UsizeWord::value),
            Some(0x0102_0304_0506_0708)
        );

        let mut out = [0; USIZE_WIRE_BYTES];
        UsizeWord::new(24).write(&mut out);
        assert_eq!(out, [0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(
            UsizeWord::new(1500).to_bytes(),
            [0xdc, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
        );
    }

    #[test]
    fn socket_token_has_literal_little_endian_bytes() {
        let token = SocketToken::new(0x8877_6655_4433_2211);
        let fixture = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        assert_eq!(token.to_bytes(), fixture);
        assert_eq!(SocketToken::read(&fixture), Some(token));
        assert_eq!(SocketToken::read(&fixture[..fixture.len() - 1]), None);
        assert_eq!(
            SocketToken::read(&fixture).map(SocketToken::value),
            Some(0x8877_6655_4433_2211)
        );

        let mut out = [0; SOCKET_TOKEN_BYTES];
        SocketToken::new(0).write(&mut out);
        assert_eq!(out, [0; 8]);
    }

    #[test]
    fn cmsg_header_has_literal_little_endian_bytes() {
        let header = CmsgHeader::new(0x1122_3344, 0x5566_7788, 0x0102_0304_0506_0708);
        let fixture = [
            0x44, 0x33, 0x22, 0x11, 0x88, 0x77, 0x66, 0x55, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03,
            0x02, 0x01,
        ];
        assert_eq!(header.bytes(), fixture);
        assert_eq!(CmsgHeader::read(&fixture), Some(header));
        assert_eq!(CmsgHeader::read(&fixture[..fixture.len() - 1]), None);
        assert_eq!(
            (header.level(), header.c_type(), header.data_len()),
            (0x1122_3344, 0x5566_7788, 0x0102_0304_0506_0708)
        );

        let fixture = [
            0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x0c, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        assert_eq!(CmsgHeader::new(1, 2, 12).bytes(), fixture);
    }

    #[test]
    fn credentials_have_literal_little_endian_bytes() {
        let credentials = Credentials::new(0x1122_3344, 0x5566_7788, 0x0102_0304);
        let fixture = [
            0x44, 0x33, 0x22, 0x11, 0x88, 0x77, 0x66, 0x55, 0x04, 0x03, 0x02, 0x01,
        ];
        assert_eq!(credentials.to_bytes(), fixture);
        assert_eq!(Credentials::read(&fixture), Some(credentials));
        assert_eq!(Credentials::read(&fixture[..fixture.len() - 1]), None);
        let decoded = Credentials::read(&fixture).unwrap();
        assert_eq!(
            (decoded.pid, decoded.uid, decoded.gid),
            (0x1122_3344, 0x5566_7788, 0x0102_0304)
        );
        assert_eq!(
            Credentials::new(-2, -3, -4).to_bytes(),
            [0xfe, 0xff, 0xff, 0xff, 0xfd, 0xff, 0xff, 0xff, 0xfc, 0xff, 0xff, 0xff,]
        );
    }

    #[test]
    fn msghdr_header_has_literal_little_endian_bytes() {
        let header = MsghdrHeader {
            name_len: 0x0102_0304_0506_0708,
            iov_size: 0x1112_1314_1516_1718,
            controllen: 0x2122_2324_2526_2728,
        };
        let fixture = [
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x18, 0x17, 0x16, 0x15, 0x14, 0x13,
            0x12, 0x11, 0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21,
        ];
        assert_eq!(header.bytes(), fixture);
        assert_eq!(MsghdrHeader::read(&fixture), Some(header));
        assert_eq!(MsghdrHeader::read(&fixture[..fixture.len() - 1]), None);
    }
}
