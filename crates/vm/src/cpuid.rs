//! The CPUID table a VMM gives the kernel with `SetCpuid`, and the lookup the kernel answers
//! guest CPUID exits from without going back to the VMM.
//!
//! The payload is up to [`MAX_ENTRIES`] records of [`CpuidEntry::BYTES`] bytes, sorted by
//! (function, index) with no duplicates, so the kernel can binary-search it. A function whose
//! subleaves differ (for example 4, 7, 0Bh, 0Dh) has one entry per index with
//! [`CpuidEntry::indexed`] set; other functions have a single entry with index 0 that answers
//! any ECX. A function not in the table answers zeros, as CPUs do for leaves above their
//! maximum.

use core::mem::{offset_of, size_of};

use simple_endian::Endianize;
use thiserror::Error;

use crate::wire::{field, put};

/// The most entries a table may hold.
pub const MAX_ENTRIES: usize = 256;

/// One CPUID answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CpuidEntry {
    /// The function (EAX on input).
    pub function: u32,
    /// The index (ECX on input), when `indexed`.
    pub index: u32,
    /// Whether the answer depends on ECX.
    pub indexed: bool,
    /// The answer: EAX, EBX, ECX, EDX.
    pub regs: [u32; 4],
}

/// The little-endian wire layout of [`CpuidEntry`]: function, index, flags, the four answer
/// registers and a reserved zero word.
#[derive(Endianize)]
#[endian(le)]
#[repr(C)]
struct CpuidRecord {
    function: u32,
    index: u32,
    flags: u32,
    eax: u32,
    ebx: u32,
    ecx: u32,
    edx: u32,
    reserved: u32,
}

const _: () = {
    assert!(size_of::<CpuidRecordWire>() == CpuidEntry::BYTES);
    assert!(offset_of!(CpuidRecordWire, function) == 0);
    assert!(offset_of!(CpuidRecordWire, index) == 4);
    assert!(offset_of!(CpuidRecordWire, flags) == 8);
    assert!(offset_of!(CpuidRecordWire, eax) == 12);
    assert!(offset_of!(CpuidRecordWire, ebx) == 16);
    assert!(offset_of!(CpuidRecordWire, ecx) == 20);
    assert!(offset_of!(CpuidRecordWire, edx) == 24);
    assert!(offset_of!(CpuidRecordWire, reserved) == 28);
};

impl CpuidRecord {
    /// Reads the wire layout from its fixed-size bytes.
    fn read(bytes: &[u8; CpuidEntry::BYTES]) -> Self {
        let wire = CpuidRecordWire {
            function: field(bytes, offset_of!(CpuidRecordWire, function)),
            index: field(bytes, offset_of!(CpuidRecordWire, index)),
            flags: field(bytes, offset_of!(CpuidRecordWire, flags)),
            eax: field(bytes, offset_of!(CpuidRecordWire, eax)),
            ebx: field(bytes, offset_of!(CpuidRecordWire, ebx)),
            ecx: field(bytes, offset_of!(CpuidRecordWire, ecx)),
            edx: field(bytes, offset_of!(CpuidRecordWire, edx)),
            reserved: field(bytes, offset_of!(CpuidRecordWire, reserved)),
        };
        wire.into()
    }

    /// The layout's fixed little-endian bytes.
    fn bytes(self) -> [u8; CpuidEntry::BYTES] {
        let wire = CpuidRecordWire::from(self);
        let mut out = [0; CpuidEntry::BYTES];
        put(
            &wire.function,
            &mut out,
            offset_of!(CpuidRecordWire, function),
        );
        put(&wire.index, &mut out, offset_of!(CpuidRecordWire, index));
        put(&wire.flags, &mut out, offset_of!(CpuidRecordWire, flags));
        put(&wire.eax, &mut out, offset_of!(CpuidRecordWire, eax));
        put(&wire.ebx, &mut out, offset_of!(CpuidRecordWire, ebx));
        put(&wire.ecx, &mut out, offset_of!(CpuidRecordWire, ecx));
        put(&wire.edx, &mut out, offset_of!(CpuidRecordWire, edx));
        put(
            &wire.reserved,
            &mut out,
            offset_of!(CpuidRecordWire, reserved),
        );
        out
    }
}

impl CpuidEntry {
    /// The record's size.
    pub const BYTES: usize = 32;

    /// The record: function, index, flags (bit 0 indexed), EAX, EBX, ECX, EDX, and a
    /// reserved zero word.
    pub fn to_bytes(&self) -> [u8; Self::BYTES] {
        CpuidRecord {
            function: self.function,
            index: self.index,
            flags: u32::from(self.indexed),
            eax: self.regs[0],
            ebx: self.regs[1],
            ecx: self.regs[2],
            edx: self.regs[3],
            reserved: 0,
        }
        .bytes()
    }

    /// The entry a record holds.
    ///
    /// # Errors
    ///
    /// [`CpuidError::Length`] when `bytes` is not [`CpuidEntry::BYTES`] long, and
    /// [`CpuidError::Reserved`] when an unknown flag or the reserved word is set, or an
    /// unindexed entry has a non-zero index.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CpuidError> {
        let bytes: &[u8; Self::BYTES] = bytes.try_into().map_err(|_| CpuidError::Length)?;
        let record = CpuidRecord::read(bytes);
        if record.flags & !1 != 0
            || record.reserved != 0
            || (record.flags == 0 && record.index != 0)
        {
            return Err(CpuidError::Reserved);
        }
        Ok(Self {
            function: record.function,
            index: record.index,
            indexed: record.flags == 1,
            regs: [record.eax, record.ebx, record.ecx, record.edx],
        })
    }

    const fn key(&self) -> (u32, u32) {
        (self.function, self.index)
    }
}

/// Checks that `entries` is a valid table: at most [`MAX_ENTRIES`], every entry one
/// [`CpuidEntry::from_bytes`] would accept (an unindexed entry has index 0), sorted by
/// (function, index), no duplicates, and each function either indexed throughout or a single
/// unindexed entry.
///
/// # Errors
///
/// [`CpuidError::TooMany`], [`CpuidError::Reserved`], [`CpuidError::Order`] or
/// [`CpuidError::MixedIndexing`].
pub fn validate(entries: &[CpuidEntry]) -> Result<(), CpuidError> {
    if entries.len() > MAX_ENTRIES {
        return Err(CpuidError::TooMany);
    }
    if entries
        .iter()
        .any(|entry| !entry.indexed && entry.index != 0)
    {
        return Err(CpuidError::Reserved);
    }
    for pair in entries.windows(2) {
        if pair[0].key() >= pair[1].key() {
            return Err(CpuidError::Order);
        }
        if pair[0].function == pair[1].function && !(pair[0].indexed && pair[1].indexed) {
            return Err(CpuidError::MixedIndexing);
        }
    }
    Ok(())
}

/// The answer for CPUID with EAX = `function` and ECX = `index`, from a table [`validate`]
/// accepted: the matching entry's registers, or zeros.
pub fn lookup(entries: &[CpuidEntry], function: u32, index: u32) -> [u32; 4] {
    let start = entries.partition_point(|entry| entry.function < function);
    let mut candidates = entries[start..]
        .iter()
        .take_while(|entry| entry.function == function);
    let found = match candidates.next() {
        Some(first) if !first.indexed => Some(first),
        Some(first) => core::iter::once(first)
            .chain(candidates)
            .find(|entry| entry.index == index),
        None => None,
    };
    found.map_or([0; 4], |entry| entry.regs)
}

/// Why a CPUID table or record was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum CpuidError {
    /// A record has the wrong length.
    #[error("a CPUID record has the wrong length")]
    Length,
    /// A record sets a reserved field.
    #[error("a CPUID record sets a reserved field")]
    Reserved,
    /// The table has more than [`MAX_ENTRIES`] entries.
    #[error("the CPUID table has more than {MAX_ENTRIES} entries")]
    TooMany,
    /// The table is not sorted, or has a duplicate.
    #[error("the CPUID table is not sorted or has a duplicate")]
    Order,
    /// A function has both indexed and unindexed entries, or several unindexed ones.
    #[error("a CPUID function mixes indexed and unindexed entries")]
    MixedIndexing,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(function: u32, index: Option<u32>, eax: u32) -> CpuidEntry {
        CpuidEntry {
            function,
            index: index.unwrap_or(0),
            indexed: index.is_some(),
            regs: [eax, 0, 0, 0],
        }
    }

    #[test]
    fn lookups() {
        let table = [
            entry(0, None, 0xd),
            entry(1, None, 0x806c1),
            entry(7, Some(0), 1),
            entry(7, Some(1), 0x10),
            entry(0x4000_0000, None, 0x4000_0001),
        ];
        assert_eq!(validate(&table), Ok(()));
        assert_eq!(lookup(&table, 1, 99)[0], 0x806c1);
        assert_eq!(lookup(&table, 7, 1)[0], 0x10);
        assert_eq!(lookup(&table, 7, 2), [0; 4]);
        assert_eq!(lookup(&table, 3, 0), [0; 4]);
        assert_eq!(lookup(&table, 0x4000_0000, 0)[0], 0x4000_0001);
        assert_eq!(lookup(&[], 0, 0), [0; 4]);
    }

    #[test]
    fn invalid_tables() {
        assert_eq!(
            validate(&[entry(1, None, 0), entry(0, None, 0)]),
            Err(CpuidError::Order)
        );
        assert_eq!(
            validate(&[entry(7, Some(0), 0), entry(7, Some(0), 0)]),
            Err(CpuidError::Order)
        );
        assert_eq!(
            validate(&[entry(7, None, 0), entry(7, Some(1), 0)]),
            Err(CpuidError::MixedIndexing)
        );
        let unindexed_with_index = CpuidEntry {
            index: 5,
            ..entry(1, None, 0)
        };
        assert_eq!(
            CpuidEntry::from_bytes(&unindexed_with_index.to_bytes()),
            Err(CpuidError::Reserved)
        );
        assert_eq!(validate(&[unindexed_with_index]), Err(CpuidError::Reserved));
        assert_eq!(
            validate(&[
                entry(0, None, 0),
                unindexed_with_index,
                entry(7, Some(0), 0)
            ]),
            Err(CpuidError::Reserved)
        );
        let many = [entry(0, None, 0); MAX_ENTRIES + 1];
        assert_eq!(validate(&many), Err(CpuidError::TooMany));
    }

    #[test]
    fn records_round_trip() {
        let leaf = entry(0xd, Some(1), 0xf);
        assert_eq!(CpuidEntry::from_bytes(&leaf.to_bytes()), Ok(leaf));
        let mut bad = leaf.to_bytes();
        bad[8] = 2;
        assert_eq!(CpuidEntry::from_bytes(&bad), Err(CpuidError::Reserved));
        let mut bad = entry(1, None, 0).to_bytes();
        bad[4] = 1;
        assert_eq!(CpuidEntry::from_bytes(&bad), Err(CpuidError::Reserved));
        let mut bad = leaf.to_bytes();
        bad[31] = 1;
        assert_eq!(CpuidEntry::from_bytes(&bad), Err(CpuidError::Reserved));
        assert_eq!(CpuidEntry::from_bytes(&bad[..16]), Err(CpuidError::Length));
    }

    #[test]
    fn cpuid_record_has_literal_little_endian_bytes() {
        let leaf = CpuidEntry {
            function: 0x0000_000d,
            index: 0x0000_0001,
            indexed: true,
            regs: [0x1122_3344, 0x5566_7788, 0x99aa_bbcc, 0xddee_ff00],
        };
        let fixture = [
            0x0d, 0x00, 0x00, 0x00, // function
            0x01, 0x00, 0x00, 0x00, // index
            0x01, 0x00, 0x00, 0x00, // flags: indexed
            0x44, 0x33, 0x22, 0x11, // eax
            0x88, 0x77, 0x66, 0x55, // ebx
            0xcc, 0xbb, 0xaa, 0x99, // ecx
            0x00, 0xff, 0xee, 0xdd, // edx
            0x00, 0x00, 0x00, 0x00, // reserved
        ];
        assert_eq!(leaf.to_bytes(), fixture);
        assert_eq!(CpuidEntry::from_bytes(&fixture), Ok(leaf));
        assert_eq!(
            CpuidEntry::from_bytes(&fixture[..31]),
            Err(CpuidError::Length)
        );
        assert_eq!(CpuidEntry::from_bytes(&[0; 33]), Err(CpuidError::Length));
    }
}
