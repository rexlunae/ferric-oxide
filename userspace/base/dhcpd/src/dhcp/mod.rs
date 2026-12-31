//! Endian-safe wire record for a DHCPv4 message.
//!
//! RFC 2131 fixes the DHCPv4 header and options layout: the transaction ID,
//! seconds, flags and magic cookie are big-endian on the wire. The record is
//! defined once as a native struct with `#[derive(Endianize)]` and
//! `#[endian(be)]`; the generated packed `DhcpWire` layout carries the
//! big-endian fields and is encoded or decoded with the `FromSlice` codec at
//! the socket boundary.
//!
//! <https://www.rfc-editor.org/rfc/rfc2131>

use std::mem::{align_of, offset_of, size_of};

use simple_endian::{Endianize, FromSlice};

/// The DHCP magic cookie that begins the options field.
pub const DHCP_MAGIC: u32 = 0x6382_5363;

/// The width in bytes of a DHCPv4 message record sent by this daemon.
pub const DHCP_MESSAGE_BYTES: usize = 548;

/// The width in bytes of the options area at the end of the record.
pub const DHCP_OPTIONS_BYTES: usize = 308;

/// A DHCPv4 message: fixed header followed by the options area.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Endianize)]
#[endian(be)]
#[wire_repr(C, packed)]
#[wire_derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Dhcp {
    /// Message opcode (`BOOTREQUEST` is 1, `BOOTREPLY` is 2).
    pub op: u8,
    /// Hardware address type (Ethernet is 1).
    pub htype: u8,
    /// Hardware address length in bytes (6 for Ethernet).
    pub hlen: u8,
    /// Relay agent hops.
    pub hops: u8,
    /// Transaction ID chosen by the client.
    pub tid: u32,
    /// Seconds since the client began acquisition.
    pub secs: u16,
    /// Broadcast and reserved flag bits.
    pub flags: u16,
    /// Client IP address ("ciaddr").
    pub ciaddr: [u8; 4],
    /// Your (assigned) IP address ("yiaddr").
    pub yiaddr: [u8; 4],
    /// Next server IP address ("siaddr").
    pub siaddr: [u8; 4],
    /// Relay agent IP address ("giaddr").
    pub giaddr: [u8; 4],
    /// Client hardware address ("chaddr").
    pub chaddr: [u8; 16],
    /// Optional server host name.
    pub sname: [u8; 64],
    /// Optional boot file name.
    pub file: [u8; 128],
    /// DHCP magic cookie, [`DHCP_MAGIC`].
    pub magic: u32,
    /// DHCP options and padding (`DHCP_OPTIONS_BYTES` bytes).
    pub options: [u8; DHCP_OPTIONS_BYTES],
}

const _: () = {
    assert!(size_of::<DhcpWire>() == DHCP_MESSAGE_BYTES);
    assert!(align_of::<DhcpWire>() == 1);
    assert!(offset_of!(DhcpWire, op) == 0);
    assert!(offset_of!(DhcpWire, htype) == 1);
    assert!(offset_of!(DhcpWire, hlen) == 2);
    assert!(offset_of!(DhcpWire, hops) == 3);
    assert!(offset_of!(DhcpWire, tid) == 4);
    assert!(offset_of!(DhcpWire, secs) == 8);
    assert!(offset_of!(DhcpWire, flags) == 10);
    assert!(offset_of!(DhcpWire, ciaddr) == 12);
    assert!(offset_of!(DhcpWire, yiaddr) == 16);
    assert!(offset_of!(DhcpWire, siaddr) == 20);
    assert!(offset_of!(DhcpWire, giaddr) == 24);
    assert!(offset_of!(DhcpWire, chaddr) == 28);
    assert!(offset_of!(DhcpWire, sname) == 44);
    assert!(offset_of!(DhcpWire, file) == 108);
    assert!(offset_of!(DhcpWire, magic) == 236);
    assert!(offset_of!(DhcpWire, options) == 240);
};

impl Dhcp {
    /// Encodes the message into its big-endian wire bytes.
    pub fn to_bytes(self) -> [u8; DHCP_MESSAGE_BYTES] {
        let wire = DhcpWire::from(self);
        let mut bytes = [0; DHCP_MESSAGE_BYTES];
        put_field(&mut bytes, offset_of!(DhcpWire, op), wire.op);
        put_field(&mut bytes, offset_of!(DhcpWire, htype), wire.htype);
        put_field(&mut bytes, offset_of!(DhcpWire, hlen), wire.hlen);
        put_field(&mut bytes, offset_of!(DhcpWire, hops), wire.hops);
        put_field(&mut bytes, offset_of!(DhcpWire, tid), wire.tid);
        put_field(&mut bytes, offset_of!(DhcpWire, secs), wire.secs);
        put_field(&mut bytes, offset_of!(DhcpWire, flags), wire.flags);
        put_array(&mut bytes, offset_of!(DhcpWire, ciaddr), &wire.ciaddr);
        put_array(&mut bytes, offset_of!(DhcpWire, yiaddr), &wire.yiaddr);
        put_array(&mut bytes, offset_of!(DhcpWire, siaddr), &wire.siaddr);
        put_array(&mut bytes, offset_of!(DhcpWire, giaddr), &wire.giaddr);
        put_array(&mut bytes, offset_of!(DhcpWire, chaddr), &wire.chaddr);
        put_array(&mut bytes, offset_of!(DhcpWire, sname), &wire.sname);
        put_array(&mut bytes, offset_of!(DhcpWire, file), &wire.file);
        put_field(&mut bytes, offset_of!(DhcpWire, magic), wire.magic);
        put_array(&mut bytes, offset_of!(DhcpWire, options), &wire.options);
        bytes
    }

    /// Decodes a message from its big-endian wire bytes.
    ///
    /// # Errors
    ///
    /// Returns an error if `bytes` is shorter than [`DHCP_MESSAGE_BYTES`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, &'static str> {
        let bytes = bytes
            .get(..DHCP_MESSAGE_BYTES)
            .ok_or("insufficient data for DHCP message")?;
        let wire = DhcpWire {
            op: read_field(bytes, offset_of!(DhcpWire, op)),
            htype: read_field(bytes, offset_of!(DhcpWire, htype)),
            hlen: read_field(bytes, offset_of!(DhcpWire, hlen)),
            hops: read_field(bytes, offset_of!(DhcpWire, hops)),
            tid: read_field(bytes, offset_of!(DhcpWire, tid)),
            secs: read_field(bytes, offset_of!(DhcpWire, secs)),
            flags: read_field(bytes, offset_of!(DhcpWire, flags)),
            ciaddr: read_array(bytes, offset_of!(DhcpWire, ciaddr)),
            yiaddr: read_array(bytes, offset_of!(DhcpWire, yiaddr)),
            siaddr: read_array(bytes, offset_of!(DhcpWire, siaddr)),
            giaddr: read_array(bytes, offset_of!(DhcpWire, giaddr)),
            chaddr: read_array(bytes, offset_of!(DhcpWire, chaddr)),
            sname: read_array(bytes, offset_of!(DhcpWire, sname)),
            file: read_array(bytes, offset_of!(DhcpWire, file)),
            magic: read_field(bytes, offset_of!(DhcpWire, magic)),
            options: read_array(bytes, offset_of!(DhcpWire, options)),
        };
        Ok(Self::from(wire))
    }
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

/// Copies a fixed-size byte-array field into `bytes` at `offset`.
fn put_array<const N: usize>(bytes: &mut [u8], offset: usize, value: &[u8; N]) {
    bytes
        .get_mut(offset..offset + N)
        .expect("a wire field starts inside its fixed-size record")
        .copy_from_slice(value);
}

/// Reads a fixed-size byte-array field at `offset` in `bytes`.
fn read_array<const N: usize>(bytes: &[u8], offset: usize) -> [u8; N] {
    bytes
        .get(offset..offset + N)
        .expect("a wire field starts inside its fixed-size record")
        .try_into()
        .expect("a wire field has its fixed width")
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

    /// A literal big-endian DHCP Discover message prefix: fixed header,
    /// magic cookie and the message-type option followed by end. The rest of
    /// the 548-byte record is zero padding.
    #[rustfmt::skip]
    const DISCOVER_PREFIX: [u8; 244] = [
        0x01, // op
        0x01, // htype
        0x06, // hlen
        0x00, // hops
        0x01, 0x02, 0x03, 0x04, // tid
        0x00, 0x05, // secs
        0x80, 0x00, // flags
        0x01, 0x02, 0x03, 0x04, // ciaddr
        0x05, 0x06, 0x07, 0x08, // yiaddr
        0x09, 0x0a, 0x0b, 0x0c, // siaddr
        0x0d, 0x0e, 0x0f, 0x10, // giaddr
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x00, 0x00, // chaddr
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // sname (64 bytes)
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // file (128 bytes)
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x63, 0x82, 0x53, 0x63, // magic
        53, 1, 1, 255, // options: message type Discover, end
    ];

    fn discover() -> Dhcp {
        let mut options = [0; DHCP_OPTIONS_BYTES];
        options[..4].copy_from_slice(&[53, 1, 1, 255]);
        Dhcp {
            op: 1,
            htype: 1,
            hlen: 6,
            hops: 0,
            tid: 0x0102_0304,
            secs: 5,
            flags: 0x8000,
            ciaddr: [1, 2, 3, 4],
            yiaddr: [5, 6, 7, 8],
            siaddr: [9, 10, 11, 12],
            giaddr: [13, 14, 15, 16],
            chaddr: [
                0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
            sname: [0; 64],
            file: [0; 128],
            magic: DHCP_MAGIC,
            options,
        }
    }

    #[test]
    fn encodes_literal_big_endian_bytes() {
        let bytes = discover().to_bytes();
        assert_eq!(&bytes[..DISCOVER_PREFIX.len()], &DISCOVER_PREFIX);
        assert!(bytes[DISCOVER_PREFIX.len()..].iter().all(|&b| b == 0));
    }

    #[test]
    fn decodes_literal_big_endian_bytes() {
        let mut bytes = [0u8; DHCP_MESSAGE_BYTES];
        bytes[..DISCOVER_PREFIX.len()].copy_from_slice(&DISCOVER_PREFIX);
        assert_eq!(Dhcp::from_bytes(&bytes).unwrap(), discover());
    }

    #[test]
    fn rejects_short_messages() {
        let bytes = [0u8; DHCP_MESSAGE_BYTES - 1];
        assert_eq!(
            Dhcp::from_bytes(&bytes),
            Err("insufficient data for DHCP message")
        );
    }
}
