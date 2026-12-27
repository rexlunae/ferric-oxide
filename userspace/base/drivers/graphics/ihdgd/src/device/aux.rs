use std::mem::{offset_of, size_of};

use common::io::Io;
use common::timeout::Timeout;
use embedded_hal::blocking::i2c::{self, Operation, SevenBitAddress, Transactional};
use simple_endian::{BigEndian, Endianize, FromSlice};

use super::ddi::*;

/// One 32-bit AUX data register word, transferred in big-endian byte order.
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(be)]
#[repr(C)]
struct AuxDataWord {
    /// The register word in host-native order.
    value: u32,
}

const _: () = {
    assert!(size_of::<AuxDataWordWire>() == 4);
    assert!(offset_of!(AuxDataWordWire, value) == 0);
};

impl AuxDataWord {
    /// Decodes one AUX data register word from its big-endian bytes.
    fn from_bytes(bytes: [u8; 4]) -> Self {
        Self::from(AuxDataWordWire {
            value: BigEndian::<u32>::read_from_slice(&bytes)
                .expect("four bytes hold a big-endian dword"),
        })
    }

    /// Encodes the register word as big-endian bytes.
    fn bytes(self) -> [u8; 4] {
        AuxDataWordWire::from(self).value.to_bits().to_ne_bytes()
    }
}

pub struct Aux<'a> {
    ddi: &'a mut Ddi,
}

impl<'a> Aux<'a> {
    pub fn new(ddi: &'a mut Ddi) -> Self {
        Self { ddi }
    }
}

impl<'a> Transactional for Aux<'a> {
    type Error = ();
    fn exec(&mut self, addr7: SevenBitAddress, full_ops: &mut [Operation<'_>]) -> Result<(), ()> {
        // Break ops into 16-byte chunks that will fit into aux data
        let mut ops = Vec::new();
        for op in full_ops.iter_mut() {
            match op {
                Operation::Read(buf) => {
                    for chunk in buf.chunks_mut(16) {
                        ops.push(Operation::Read(chunk));
                    }
                }
                Operation::Write(buf) => {
                    for chunk in buf.chunks(16) {
                        ops.push(Operation::Write(chunk));
                    }
                }
            }
        }

        let ops_len = ops.len();
        for (i, op) in ops.iter_mut().enumerate() {
            // Write header and data
            let mut header = 0;
            match op {
                Operation::Read(_) => {
                    header |= 1 << 4;
                }
                Operation::Write(_) => (),
            }
            if (i + 1) < ops_len {
                // Middle of transaction
                header |= 1 << 6;
            }
            let mut aux_datas = [0u8; 20];
            let mut aux_data_i = 0;
            aux_datas[aux_data_i] = header;
            aux_data_i += 1;
            //TODO: what is this byte?
            aux_datas[aux_data_i] = 0;
            aux_data_i += 1;
            aux_datas[aux_data_i] = addr7;
            aux_data_i += 1;
            match op {
                Operation::Read(buf) => {
                    if !buf.is_empty() {
                        aux_datas[aux_data_i] = (buf.len() - 1) as u8;
                        aux_data_i += 1;
                    }
                }
                Operation::Write(buf) => {
                    if !buf.is_empty() {
                        aux_datas[aux_data_i] = (buf.len() - 1) as u8;
                        aux_data_i += 1;
                        for b in buf.iter() {
                            aux_datas[aux_data_i] = *b;
                            aux_data_i += 1;
                        }
                    }
                }
            }

            // Write data to registers (big endian, dword access only)
            for (i, chunk) in aux_datas.chunks(4).enumerate() {
                let mut bytes = [0; 4];
                bytes[..chunk.len()].copy_from_slice(chunk);
                self.ddi.aux_datas[i].write(AuxDataWord::from_bytes(bytes).value);
            }

            self.ddi.aux_ctl.modify(|v| {
                // Set length
                v.set_size(aux_data_i as u32)
                    // Set timeout
                    .set_timeout_timeout4000us()
                    // Set I/O select to legacy (cleared)
                    //TODO: TBT support?
                    .set_io_select_legacy()
                    // Start transaction
                    .set_busy(true)
            });

            // Wait while busy
            let timeout = Timeout::from_secs(1);
            while self.ddi.aux_ctl.read().busy() {
                timeout.run().map_err(|()| {
                    log::debug!(
                        "AUX I2C transaction wait timeout 0x{:08X}",
                        self.ddi.aux_ctl.read().raw()
                    );
                    ()
                })?;
            }

            // Read result
            let v = self.ddi.aux_ctl.read();
            if v.timeout_error() {
                log::debug!("AUX I2C transaction timeout error");
                return Err(());
            }
            if v.receive_error() {
                log::debug!("AUX I2C transaction receive error");
                return Err(());
            }
            if !v.done() {
                log::debug!("AUX I2C transaction done not set");
                return Err(());
            }

            // Read data from registers (big endian, dword access only)
            for (i, chunk) in aux_datas.chunks_mut(4).enumerate() {
                let bytes = AuxDataWord {
                    value: self.ddi.aux_datas[i].read(),
                }
                .bytes();
                chunk.copy_from_slice(&bytes[..chunk.len()]);
            }

            aux_data_i = 0;
            let response = aux_datas[aux_data_i];
            if response != 0 {
                log::debug!("AUX I2C unexpected response {:02X}", response);
                return Err(());
            }
            aux_data_i += 1;
            match op {
                Operation::Read(buf) => {
                    if !buf.is_empty() {
                        for b in buf.iter_mut() {
                            *b = aux_datas[aux_data_i];
                            aux_data_i += 1;
                        }
                    }
                }
                Operation::Write(_) => (),
            }
        }

        Ok(())
    }
}

impl<'a> i2c::WriteRead for Aux<'a> {
    type Error = ();
    fn write_read(
        &mut self,
        addr7: SevenBitAddress,
        bytes: &[u8],
        buffer: &mut [u8],
    ) -> Result<(), ()> {
        self.exec(
            addr7,
            &mut [Operation::Write(bytes), Operation::Read(buffer)],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aux_data_word_has_literal_big_endian_bytes() {
        assert_eq!(size_of::<AuxDataWordWire>(), 4);
        assert_eq!(offset_of!(AuxDataWordWire, value), 0);

        let fixture = [0x12, 0x34, 0x56, 0x78];
        let word = AuxDataWord::from_bytes(fixture);
        assert_eq!(word.value, 0x1234_5678);
        assert_eq!(word.bytes(), fixture);
    }

    #[test]
    fn aux_data_word_distinguishes_byte_order() {
        let fixture = [0x80, 0x00, 0x00, 0x01];
        let word = AuxDataWord::from_bytes(fixture);
        assert_eq!(word.value, 0x8000_0001);
        assert_eq!(word.bytes(), fixture);
    }
}
