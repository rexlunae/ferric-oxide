// Copyright 2016 The Rust Project Developers. See the COPYRIGHT
// file at the top-level directory of this distribution and at
// http://rust-lang.org/COPYRIGHT.
//
// Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
// option. This file may not be copied, modified, or distributed
// except according to those terms.

pub use self::{answer::DnsAnswer, query::DnsQuery};

use alloc::{string::String, vec::Vec};
use core::mem::{offset_of, size_of};

use simple_endian::{BigEndian, Endianize, FromSlice};

mod answer;
mod query;

/// The big-endian wire header of a DNS message (`RFC 1035` §4.1.1).
#[derive(Endianize, Clone, Copy, Debug, PartialEq, Eq)]
#[endian(be)]
#[repr(C)]
struct DnsHeader {
    transaction_id: u16,
    flags: u16,
    qdcount: u16,
    ancount: u16,
    nscount: u16,
    arcount: u16,
}

/// The DNS message header's fixed wire length in bytes.
const DNS_HEADER_BYTES: usize = 12;

const _: () = {
    assert!(size_of::<DnsHeaderWire>() == DNS_HEADER_BYTES);
    assert!(offset_of!(DnsHeaderWire, transaction_id) == 0);
    assert!(offset_of!(DnsHeaderWire, flags) == 2);
    assert!(offset_of!(DnsHeaderWire, qdcount) == 4);
    assert!(offset_of!(DnsHeaderWire, ancount) == 6);
    assert!(offset_of!(DnsHeaderWire, nscount) == 8);
    assert!(offset_of!(DnsHeaderWire, arcount) == 10);
};

impl DnsHeader {
    /// Appends the header's big-endian bytes to `data`.
    fn write(self, data: &mut Vec<u8>) {
        let wire = DnsHeaderWire::from(self);
        push_be_u16_field(data, wire.transaction_id);
        push_be_u16_field(data, wire.flags);
        push_be_u16_field(data, wire.qdcount);
        push_be_u16_field(data, wire.ancount);
        push_be_u16_field(data, wire.nscount);
        push_be_u16_field(data, wire.arcount);
    }

    /// Reads a header from the start of `data`.
    fn read(data: &[u8]) -> Option<Self> {
        let bytes = data.get(..DNS_HEADER_BYTES)?;
        let field = |offset| read_be_u16_field(bytes, offset);
        Some(Self::from(DnsHeaderWire {
            transaction_id: field(offset_of!(DnsHeaderWire, transaction_id))?,
            flags: field(offset_of!(DnsHeaderWire, flags))?,
            qdcount: field(offset_of!(DnsHeaderWire, qdcount))?,
            ancount: field(offset_of!(DnsHeaderWire, ancount))?,
            nscount: field(offset_of!(DnsHeaderWire, nscount))?,
            arcount: field(offset_of!(DnsHeaderWire, arcount))?,
        }))
    }
}

/// Appends one big-endian `u16` to `data`.
fn push_be_u16(data: &mut Vec<u8>, value: u16) {
    push_be_u16_field(data, BigEndian::from(value));
}

/// Appends one endian-wrapped big-endian `u16` field to `data`.
fn push_be_u16_field(data: &mut Vec<u8>, value: BigEndian<u16>) {
    value
        .write_to_extend(data)
        .expect("a u16 fits its two big-endian bytes");
}

/// Reads one endian-wrapped big-endian `u16` field at `offset` in `data`.
fn read_be_u16_field(data: &[u8], offset: usize) -> Option<BigEndian<u16>> {
    BigEndian::<u16>::read_from_slice(data.get(offset..)?).ok()
}

#[derive(Clone, Debug)]
pub struct Dns {
    pub transaction_id: u16,
    pub flags: u16,
    pub queries: Vec<DnsQuery>,
    pub answers: Vec<DnsAnswer>,
}

impl Dns {
    pub fn compile(&self) -> Vec<u8> {
        let mut data = Vec::new();

        macro_rules! push_u8 {
            ($value:expr) => {
                data.push($value);
            };
        }

        DnsHeader {
            transaction_id: self.transaction_id,
            flags: self.flags,
            qdcount: u16::try_from(self.queries.len()).expect("shouldn't exceed u16::MAX"),
            ancount: u16::try_from(self.answers.len()).expect("shouldn't exceed u16::MAX"),
            nscount: 0,
            arcount: 0,
        }
        .write(&mut data);

        for query in self.queries.iter() {
            for part in query.name.split('.') {
                push_u8!(u8::try_from(part.len()).expect("shouldn't exceed u8::MAX"));
                data.extend_from_slice(part.as_bytes());
            }
            push_u8!(0);
            push_be_u16(&mut data, query.q_type);
            push_be_u16(&mut data, query.q_class);
        }
        data
    }

    pub fn parse(data: &[u8]) -> Result<Self, String> {
        let name_ind = 0b1100_0000u8;
        let mut i: usize;

        macro_rules! pop_u8 {
            () => {{
                i += 1;
                if i > data.len() {
                    return Err(format!("{}: {}: pop_u8", file!(), line!()));
                }
                data[i - 1]
            }};
        }

        macro_rules! pop_n16 {
            () => {{
                i += 2;
                if i > data.len() {
                    return Err(format!("{}: {}: pop_n16", file!(), line!()));
                }
                match BigEndian::<u16>::read_from_slice(&data[i - 2..i]) {
                    Ok(value) => value.to_native(),
                    Err(_) => return Err(format!("{}: {}: pop_n16", file!(), line!())),
                }
            }};
        }

        macro_rules! pop_data {
            () => {{
                let mut data = Vec::new();

                let data_len = pop_n16!();
                for _data_i in 0..data_len {
                    data.push(pop_u8!());
                }

                data
            }};
        }

        macro_rules! pop_name {
            () => {{
                let mut name = String::new();
                let old_i = i;

                loop {
                    let name_len = pop_u8!();
                    if name_len & name_ind == name_ind {
                        i -= 1;
                        i = (pop_n16!() - ((u16::from(name_ind)) << 8)) as usize;
                        continue;
                    }
                    if name_len == 0 {
                        break;
                    }
                    if !name.is_empty() {
                        name.push('.');
                    }
                    for _name_i in 0..name_len {
                        name.push(pop_u8!() as char);
                    }
                }

                if i <= old_i {
                    i = old_i + 2;
                }

                name
            }};
        }

        let header =
            DnsHeader::read(data).ok_or_else(|| format!("{}: {}: pop_n16", file!(), line!()))?;
        i = DNS_HEADER_BYTES;
        let transaction_id = header.transaction_id;
        let flags = header.flags;
        let queries_len = header.qdcount;
        let answers_len = header.ancount;

        let mut queries = Vec::new();
        for _query_i in 0..queries_len {
            queries.push(DnsQuery {
                name: pop_name!(),
                q_type: pop_n16!(),
                q_class: pop_n16!(),
            });
        }

        let mut answers = Vec::new();
        for _answer_i in 0..answers_len {
            answers.push(DnsAnswer {
                name: pop_name!(),
                a_type: pop_n16!(),
                a_class: pop_n16!(),
                ttl_a: pop_n16!(),
                ttl_b: pop_n16!(),
                data: pop_data!(),
            });
        }

        Ok(Dns {
            transaction_id,
            flags,
            queries,
            answers,
        })
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::String;

    use super::*;

    #[test]
    fn dns_header_has_literal_big_endian_bytes() {
        let header = DnsHeader {
            transaction_id: 0x1234,
            flags: 0x8180,
            qdcount: 1,
            ancount: 2,
            nscount: 3,
            arcount: 4,
        };
        let fixture = [
            0x12, 0x34, 0x81, 0x80, 0x00, 0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x04,
        ];
        let mut bytes = Vec::new();
        header.write(&mut bytes);
        assert_eq!(bytes.as_slice(), fixture);
        assert_eq!(DnsHeader::read(&fixture), Some(header));
        assert_eq!(DnsHeader::read(&fixture[..fixture.len() - 1]), None);
    }

    #[test]
    fn dns_query_compiles_to_literal_big_endian_bytes() {
        let dns = Dns {
            transaction_id: 0x1234,
            flags: 0x0100,
            queries: alloc::vec![DnsQuery {
                name: String::from("example.com"),
                q_type: 1,
                q_class: 1,
            }],
            answers: Vec::new(),
        };
        let fixture = [
            0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, b'e',
            b'x', b'a', b'm', b'p', b'l', b'e', 0x03, b'c', b'o', b'm', 0x00, 0x00, 0x01, 0x00,
            0x01,
        ];
        assert_eq!(dns.compile().as_slice(), fixture);
        let parsed = Dns::parse(&fixture).unwrap();
        assert_eq!(parsed.transaction_id, 0x1234);
        assert_eq!(parsed.flags, 0x0100);
        assert_eq!(parsed.queries.len(), 1);
        assert_eq!(parsed.queries[0].name, "example.com");
        assert_eq!(parsed.queries[0].q_type, 1);
        assert_eq!(parsed.queries[0].q_class, 1);
    }

    #[test]
    fn dns_u16_fields_are_big_endian() {
        let mut bytes = Vec::new();
        push_be_u16(&mut bytes, 0x1234);
        assert_eq!(bytes.as_slice(), &[0x12, 0x34]);
        assert_eq!(
            BigEndian::<u16>::read_from_slice(&bytes)
                .unwrap()
                .to_native(),
            0x1234
        );
    }
}
