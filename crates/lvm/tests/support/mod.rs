//! Fixture serialization through the same endian boundary as the on-disk records.
use simple_endian::{FromSlice, LittleEndian, SpecificEndian};

/// The little-endian bytes of a fixture field.
pub fn encode<T: SpecificEndian<T>>(value: LittleEndian<T>) -> Vec<u8>
where
    LittleEndian<T>: FromSlice,
{
    let mut bytes = Vec::new();
    value
        .write_to_extend(&mut bytes)
        .expect("a supported integer fixture field");
    bytes
}
