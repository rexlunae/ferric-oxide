//! Endian-safe wire records for the netstack scheme's message buffers.
//!
//! The socket scheme's `recvmsg` buffer is a byte stream written by relibc: three
//! little-endian `usize` length words, the peer address, a little-endian payload length
//! word and the payload. The ICMP echo buffer starts with a big-endian `u16` sequence
//! number. Each fixed layout is a `simple_endian` [`Endianize`] record read and written
//! through its `FromSlice` codec, so byte order lives in the type rather than in manual
//! conversions.
//!
//! Redox targets are 64-bit, so a native `usize` word in the scheme ABI is exactly eight
//! bytes; the compile-time assertions below reject any other width.

use std::mem::{offset_of, size_of};

use simple_endian::{Endianize, FromSlice};

/// The width in bytes of a little-endian `usize` word in a scheme message buffer.
pub(crate) const USIZE_WIRE_BYTES: usize = size_of::<usize>();

const _: () = assert!(USIZE_WIRE_BYTES == size_of::<u64>());

/// The three little-endian `usize` length words that open a `recvmsg` buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RecvMsgHeader {
    /// Reserved space for the peer name, including its own length word.
    pub(crate) name_len: usize,
    /// Reserved space for the payload.
    pub(crate) iov_size: usize,
    /// Reserved space for control messages.
    pub(crate) controllen: usize,
}

/// The little-endian wire layout of [`RecvMsgHeader`].
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct RecvMsgHeaderLayout {
    name_len: u64,
    iov_size: u64,
    controllen: u64,
}

const _: () = assert!(size_of::<RecvMsgHeaderLayoutWire>() == 3 * USIZE_WIRE_BYTES);

impl RecvMsgHeader {
    /// Reads the header from the start of `bytes`, or `None` when `bytes` is too short.
    pub(crate) fn read(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.get(..size_of::<RecvMsgHeaderLayoutWire>())?;
        let wire = RecvMsgHeaderLayoutWire {
            name_len: read_field(bytes, offset_of!(RecvMsgHeaderLayoutWire, name_len))?,
            iov_size: read_field(bytes, offset_of!(RecvMsgHeaderLayoutWire, iov_size))?,
            controllen: read_field(bytes, offset_of!(RecvMsgHeaderLayoutWire, controllen))?,
        };
        let layout = RecvMsgHeaderLayout::from(wire);
        Some(Self {
            name_len: layout.name_len as usize,
            iov_size: layout.iov_size as usize,
            controllen: layout.controllen as usize,
        })
    }

    /// The header's little-endian wire bytes.
    #[cfg(test)]
    fn bytes(self) -> [u8; 3 * USIZE_WIRE_BYTES] {
        let wire = RecvMsgHeaderLayoutWire::from(RecvMsgHeaderLayout {
            name_len: self.name_len as u64,
            iov_size: self.iov_size as u64,
            controllen: self.controllen as u64,
        });
        let mut bytes = [0; 3 * USIZE_WIRE_BYTES];
        put_field(
            &mut bytes,
            offset_of!(RecvMsgHeaderLayoutWire, name_len),
            wire.name_len,
        );
        put_field(
            &mut bytes,
            offset_of!(RecvMsgHeaderLayoutWire, iov_size),
            wire.iov_size,
        );
        put_field(
            &mut bytes,
            offset_of!(RecvMsgHeaderLayoutWire, controllen),
            wire.controllen,
        );
        bytes
    }
}

/// One little-endian `usize` length word in a `recvmsg` buffer.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(le)]
#[repr(C)]
pub(crate) struct RecvMsgLength {
    value: u64,
}

const _: () = assert!(size_of::<RecvMsgLengthWire>() == USIZE_WIRE_BYTES);

impl RecvMsgLength {
    /// The length word for `value`.
    pub(crate) fn new(value: usize) -> Self {
        Self {
            value: value as u64,
        }
    }

    /// Writes the word's little-endian bytes to the start of `bytes`.
    pub(crate) fn write(self, bytes: &mut [u8]) {
        assert!(
            bytes.len() >= USIZE_WIRE_BYTES,
            "a recvmsg length word fits its buffer"
        );
        let wire = RecvMsgLengthWire::from(self);
        put_field(bytes, offset_of!(RecvMsgLengthWire, value), wire.value);
    }

    /// Reads a word from the start of `bytes`, or `None` when `bytes` is too short.
    #[cfg(test)]
    fn read(bytes: &[u8]) -> Option<Self> {
        let wire = RecvMsgLengthWire {
            value: read_field(bytes, offset_of!(RecvMsgLengthWire, value))?,
        };
        Some(Self::from(wire))
    }

    /// The native length.
    #[cfg(test)]
    fn value(self) -> usize {
        self.value as usize
    }
}

/// The big-endian `u16` sequence number that prefixes an ICMP echo payload.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(be)]
#[repr(C)]
pub(crate) struct IcmpEchoPrefix {
    seq_no: u16,
}

/// The width in bytes of an [`IcmpEchoPrefix`].
pub(crate) const ICMP_ECHO_PREFIX_BYTES: usize = size_of::<u16>();

const _: () = assert!(size_of::<IcmpEchoPrefixWire>() == ICMP_ECHO_PREFIX_BYTES);

impl IcmpEchoPrefix {
    /// The prefix for `seq_no`.
    pub(crate) fn new(seq_no: u16) -> Self {
        Self { seq_no }
    }

    /// Reads a prefix from the start of `bytes`, or `None` when `bytes` is too short.
    pub(crate) fn read(bytes: &[u8]) -> Option<Self> {
        let wire = IcmpEchoPrefixWire {
            seq_no: read_field(bytes, offset_of!(IcmpEchoPrefixWire, seq_no))?,
        };
        Some(Self::from(wire))
    }

    /// Writes the prefix's big-endian bytes to the start of `bytes`.
    pub(crate) fn write(self, bytes: &mut [u8]) {
        assert!(
            bytes.len() >= ICMP_ECHO_PREFIX_BYTES,
            "an ICMP echo prefix fits its buffer"
        );
        let wire = IcmpEchoPrefixWire::from(self);
        put_field(bytes, offset_of!(IcmpEchoPrefixWire, seq_no), wire.seq_no);
    }

    /// The native sequence number.
    pub(crate) fn seq_no(self) -> u16 {
        self.seq_no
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
    fn recv_msg_header_has_literal_little_endian_bytes() {
        let header = RecvMsgHeader {
            name_len: 0x0102_0304_0506_0708,
            iov_size: 0x1112_1314_1516_1718,
            controllen: 0x2122_2324_2526_2728,
        };
        let fixture = [
            0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x18, 0x17, 0x16, 0x15, 0x14, 0x13,
            0x12, 0x11, 0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21,
        ];
        assert_eq!(header.bytes(), fixture);
        assert_eq!(RecvMsgHeader::read(&fixture), Some(header));
        assert_eq!(RecvMsgHeader::read(&fixture[..fixture.len() - 1]), None);
    }

    #[test]
    fn recv_msg_length_has_literal_little_endian_bytes() {
        let mut word = [0; USIZE_WIRE_BYTES];
        RecvMsgLength::new(0x0102_0304_0506_0708).write(&mut word);
        let fixture = [0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01];
        assert_eq!(word, fixture);
        assert_eq!(
            RecvMsgLength::read(&fixture).map(RecvMsgLength::value),
            Some(0x0102_0304_0506_0708)
        );

        RecvMsgLength::new(24).write(&mut word);
        assert_eq!(word, [0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);

        let mut message = [0; 2 * USIZE_WIRE_BYTES];
        RecvMsgLength::new(24).write(&mut message);
        RecvMsgLength::new(1500).write(&mut message[USIZE_WIRE_BYTES..]);
        assert_eq!(
            message,
            [
                0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xdc, 0x05, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00,
            ]
        );
    }

    #[test]
    fn icmp_echo_prefix_has_literal_big_endian_bytes() {
        let prefix = IcmpEchoPrefix::new(0x1234);
        let fixture = [0x12, 0x34];
        let mut out = [0; ICMP_ECHO_PREFIX_BYTES];
        prefix.write(&mut out);
        assert_eq!(out, fixture);
        assert_eq!(IcmpEchoPrefix::read(&fixture), Some(prefix));
        assert_eq!(IcmpEchoPrefix::read(&fixture[..1]), None);

        let mut out = [0; ICMP_ECHO_PREFIX_BYTES];
        IcmpEchoPrefix::new(2).write(&mut out);
        assert_eq!(out, [0x00, 0x02]);
    }
}
