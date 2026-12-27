//! Fixture serialization through the same endian boundary as the on-disk records.
use simple_endian::{BigEndian, FromSlice, SpecificEndian};

/// The big-endian bytes of a fixture field.
pub fn encode<T: SpecificEndian<T>>(value: BigEndian<T>) -> Vec<u8>
where
    BigEndian<T>: FromSlice,
{
    let mut bytes = Vec::new();
    value
        .write_to_extend(&mut bytes)
        .expect("a supported integer fixture field");
    bytes
}
