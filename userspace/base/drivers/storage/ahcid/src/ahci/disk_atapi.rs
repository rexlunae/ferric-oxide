//! ATAPI disk access over AHCI, including SCSI READ CAPACITY(10) and READ(10) wire records.
//!
//! The SCSI READ CAPACITY(10) response and READ(10) command descriptor block carry
//! big-endian fields. They are modeled as `simple_endian` `Endianize` records whose
//! generated wire types pin the byte layout, and are decoded or encoded through the
//! `FromSlice` slice codec at the command boundary.

#![allow(dead_code)]

use std::convert::TryInto;
use std::mem::{align_of, offset_of, size_of};
use std::ptr;

use common::dma::Dma;
use simple_endian::{Endianize, FromSlice};
use syscall::error::{Error, Result, EBADF};

use super::hba::{HbaCmdHeader, HbaCmdTable, HbaPort};
use super::Disk;

const SCSI_READ_CAPACITY: u8 = 0x25;
const SCSI_READ10: u8 = 0x28;

/// A SCSI READ CAPACITY(10) parameter data response (SBC-3, section 5.15).
///
/// The device returns the last logical block address and the logical block length,
/// both as big-endian 32-bit words.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Endianize)]
#[endian(be)]
#[wire_repr(C)]
#[wire_derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
struct ReadCapacity10 {
    /// The last logical block address, which is one less than the block count.
    last_lba: u32,
    /// The logical block length in bytes.
    block_length: u32,
}

const _: () = {
    assert!(size_of::<ReadCapacity10Wire>() == 8);
    assert!(align_of::<ReadCapacity10Wire>() == 4);
    assert!(offset_of!(ReadCapacity10Wire, last_lba) == 0);
    assert!(offset_of!(ReadCapacity10Wire, block_length) == 4);
};

impl ReadCapacity10 {
    /// Decodes the response from its eight big-endian wire bytes.
    fn from_bytes(bytes: &[u8; 8]) -> Self {
        let wire = ReadCapacity10Wire {
            last_lba: read_field(bytes, offset_of!(ReadCapacity10Wire, last_lba)),
            block_length: read_field(bytes, offset_of!(ReadCapacity10Wire, block_length)),
        };
        Self::from(wire)
    }
}

/// A SCSI READ(10) command descriptor block (SBC-3, section 5.11) in a 16-byte ATAPI packet.
///
/// The logical block address and transfer length are big-endian; the remaining bytes are
/// zero in the packets this driver sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Endianize)]
#[endian(be)]
#[wire_repr(C, packed)]
#[wire_derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
struct Read10Cdb {
    /// The operation code, [`SCSI_READ10`].
    opcode: u8,
    /// The obsolete/flags byte.
    flags: u8,
    /// The starting logical block address.
    lba: u32,
    /// The group number.
    group_number: u8,
    /// The number of logical blocks to transfer.
    transfer_length: u16,
    /// The control byte.
    control: u8,
    /// Reserved bytes finishing the 16-byte packet.
    reserved: [u8; 6],
}

const _: () = {
    assert!(size_of::<Read10CdbWire>() == 16);
    assert!(align_of::<Read10CdbWire>() == 1);
    assert!(offset_of!(Read10CdbWire, opcode) == 0);
    assert!(offset_of!(Read10CdbWire, flags) == 1);
    assert!(offset_of!(Read10CdbWire, lba) == 2);
    assert!(offset_of!(Read10CdbWire, group_number) == 6);
    assert!(offset_of!(Read10CdbWire, transfer_length) == 7);
    assert!(offset_of!(Read10CdbWire, control) == 9);
    assert!(offset_of!(Read10CdbWire, reserved) == 10);
};

impl Read10Cdb {
    /// Builds a READ(10) command for `lba` and `transfer_length` blocks.
    fn new(lba: u32, transfer_length: u16) -> Self {
        Self {
            opcode: SCSI_READ10,
            flags: 0,
            lba,
            group_number: 0,
            transfer_length,
            control: 0,
            reserved: [0; 6],
        }
    }

    /// Encodes the command descriptor block into its 16-byte packet.
    fn bytes(&self) -> [u8; 16] {
        let wire = Read10CdbWire::from(*self);
        let mut bytes = [0; 16];
        put_field(&mut bytes, offset_of!(Read10CdbWire, opcode), wire.opcode);
        put_field(&mut bytes, offset_of!(Read10CdbWire, flags), wire.flags);
        put_field(&mut bytes, offset_of!(Read10CdbWire, lba), wire.lba);
        put_field(
            &mut bytes,
            offset_of!(Read10CdbWire, group_number),
            wire.group_number,
        );
        put_field(
            &mut bytes,
            offset_of!(Read10CdbWire, transfer_length),
            wire.transfer_length,
        );
        put_field(&mut bytes, offset_of!(Read10CdbWire, control), wire.control);
        let reserved = wire.reserved;
        let reserved_offset = offset_of!(Read10CdbWire, reserved);
        bytes[reserved_offset..reserved_offset + reserved.len()].copy_from_slice(&reserved);
        bytes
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

pub struct DiskATAPI {
    id: usize,
    port: &'static mut HbaPort,
    size: u64,
    clb: Dma<[HbaCmdHeader; 32]>,
    ctbas: [Dma<HbaCmdTable>; 32],
    _fb: Dma<[u8; 256]>,
    // Just using the same buffer size as DiskATA
    // Although the sector size is different (and varies)
    buf: Dma<[u8; 256 * 512]>,
    blk_count: u32,
    blk_size: u32,
}

impl DiskATAPI {
    pub fn new(id: usize, port: &'static mut HbaPort) -> Result<Self> {
        let mut clb = unsafe { Dma::zeroed()?.assume_init() };

        let mut ctbas: [_; 32] = (0..32)
            .map(|_| Ok(unsafe { Dma::zeroed()?.assume_init() }))
            .collect::<Result<Vec<_>>>()?
            .try_into()
            .unwrap_or_else(|_| unreachable!());

        let mut fb = unsafe { Dma::zeroed()?.assume_init() };
        let mut buf = unsafe { Dma::zeroed()?.assume_init() };

        port.init(&mut clb, &mut ctbas, &mut fb)?;

        let size = unsafe { port.identify_packet(&mut clb, &mut ctbas).unwrap_or(0) };

        let mut cmd = [0; 16];
        cmd[0] = SCSI_READ_CAPACITY;
        port.atapi_dma(&cmd, 8, &mut clb, &mut ctbas, &mut buf)?;

        let capacity_bytes: [u8; size_of::<ReadCapacity10Wire>()] = buf
            [..size_of::<ReadCapacity10Wire>()]
            .try_into()
            .expect("READ CAPACITY(10) response is eight bytes");
        let capacity = ReadCapacity10::from_bytes(&capacity_bytes);
        // Instead of a count, contains number of last LBA, so add 1
        let blk_count = capacity.last_lba + 1;
        let blk_size = capacity.block_length;

        Ok(DiskATAPI {
            id,
            port,
            size,
            clb,
            ctbas,
            _fb: fb,
            buf,
            blk_count,
            blk_size,
        })
    }
}

impl Disk for DiskATAPI {
    fn block_size(&self) -> u32 {
        self.blk_size
    }

    fn size(&self) -> u64 {
        u64::from(self.blk_count) * u64::from(self.blk_size)
    }

    async fn read(&mut self, block: u64, buffer: &mut [u8]) -> Result<usize> {
        // TODO: Handle audio CDs, which use special READ CD command

        let blk_len = self.blk_size;
        let sectors = buffer.len() as u32 / blk_len;

        let mut sector = 0;
        let buf_len = (256 * 512) / blk_len;
        let buf_size = buf_len * blk_len;
        while sectors - sector >= buf_len {
            let cmd = Read10Cdb::new(block as u32 + sector, buf_len as u16).bytes();
            self.port.atapi_dma(
                &cmd,
                buf_size,
                &mut self.clb,
                &mut self.ctbas,
                &mut self.buf,
            )?;

            unsafe {
                ptr::copy(
                    self.buf.as_ptr(),
                    buffer
                        .as_mut_ptr()
                        .offset(sector as isize * blk_len as isize),
                    buf_size as usize,
                );
            }

            sector += blk_len;
        }
        if sector < sectors {
            let cmd = Read10Cdb::new(block as u32 + sector, (sectors - sector) as u16).bytes();
            self.port.atapi_dma(
                &cmd,
                buf_size,
                &mut self.clb,
                &mut self.ctbas,
                &mut self.buf,
            )?;

            unsafe {
                ptr::copy(
                    self.buf.as_ptr(),
                    buffer
                        .as_mut_ptr()
                        .offset(sector as isize * blk_len as isize),
                    ((sectors - sector) * blk_len) as usize,
                );
            }

            sector += sectors - sector;
        }

        Ok((sector * blk_len) as usize)
    }

    async fn write(&mut self, _block: u64, _buffer: &[u8]) -> Result<usize> {
        Err(Error::new(EBADF)) // TODO: Implement writing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_capacity10_parses_literal_big_endian_bytes() {
        let fixture = [
            0x12, 0x34, 0x56, 0x78, // last LBA 0x1234_5678
            0x9A, 0xBC, 0xDE, 0xF0, // block length 0x9ABC_DEF0
        ];
        let capacity = ReadCapacity10::from_bytes(&fixture);
        assert_eq!(capacity.last_lba, 0x1234_5678);
        assert_eq!(capacity.block_length, 0x9ABC_DEF0);

        let wire = ReadCapacity10Wire::from(capacity);
        let mut encoded = [0; 8];
        put_field(
            &mut encoded,
            offset_of!(ReadCapacity10Wire, last_lba),
            wire.last_lba,
        );
        put_field(
            &mut encoded,
            offset_of!(ReadCapacity10Wire, block_length),
            wire.block_length,
        );
        assert_eq!(encoded, fixture);
    }

    #[test]
    fn read10_cdb_encodes_literal_big_endian_bytes() {
        let fixture = [
            0x28, // READ(10)
            0x00, // flags
            0x12, 0x34, 0x56, 0x78, // LBA 0x1234_5678
            0x00, // group number
            0xAB, 0xCD, // transfer length 0xABCD
            0x00, // control
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // reserved
        ];
        let cdb = Read10Cdb::new(0x1234_5678, 0xABCD);
        assert_eq!(cdb.bytes(), fixture);
    }

    #[test]
    fn read10_cdb_decodes_literal_big_endian_bytes() {
        let fixture = [
            0x28, // READ(10)
            0x00, // flags
            0x12, 0x34, 0x56, 0x78, // LBA 0x1234_5678
            0x00, // group number
            0xAB, 0xCD, // transfer length 0xABCD
            0x00, // control
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // reserved
        ];
        let wire = Read10CdbWire {
            opcode: read_field(&fixture, offset_of!(Read10CdbWire, opcode)),
            flags: read_field(&fixture, offset_of!(Read10CdbWire, flags)),
            lba: read_field(&fixture, offset_of!(Read10CdbWire, lba)),
            group_number: read_field(&fixture, offset_of!(Read10CdbWire, group_number)),
            transfer_length: read_field(&fixture, offset_of!(Read10CdbWire, transfer_length)),
            control: read_field(&fixture, offset_of!(Read10CdbWire, control)),
            reserved: fixture[10..16]
                .try_into()
                .expect("six reserved bytes finish the CDB"),
        };
        assert_eq!(Read10Cdb::from(wire), Read10Cdb::new(0x1234_5678, 0xABCD));
    }

    #[test]
    fn read10_cdb_byte_order_is_not_native() {
        let cdb = Read10Cdb::new(1, 1);
        assert_eq!(
            cdb.bytes(),
            [
                0x28, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00
            ]
        );
    }
}
