//! Recovery-flag editing in the ext4 superblock ("The Super Block", Ext4 Disk Layout).
//! The superblock's shared `Endianize` record carries every byte, so rewriting the feature
//! words and the checksum leaves every other byte of the 1024-byte superblock unchanged.

use crate::journal::map::{CHECKSUM_AT, RO_COMPAT_METADATA_CSUM};
use crate::superblock::{INCOMPAT_RECOVER, SIZE, Superblock};

/// Set the recovery flag and, when enabled, reseal the checksum.
///
/// # Errors
/// Returns an I/O error when `sb` is shorter than the superblock layout.
pub(crate) fn put_recover_flag(sb: &mut [u8], recover: bool) -> std::io::Result<()> {
    let mut record = Superblock::read(sb).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "a superblock is 1024 bytes",
        )
    })?;
    record.feature_incompat &= !INCOMPAT_RECOVER;
    if recover {
        record.feature_incompat |= INCOMPAT_RECOVER;
    }
    record
        .write(&mut sb[..SIZE])
        .expect("the length was checked and the record fits the superblock");
    if record.feature_ro_compat & RO_COMPAT_METADATA_CSUM != 0 {
        // CRC32C covers the updated feature word but excludes s_checksum itself.
        let checksum = ferric_jbd2::crc32c(&[&sb[..CHECKSUM_AT]]);
        record.checksum = checksum;
        record
            .write(&mut sb[..SIZE])
            .expect("the length was checked and the record fits the superblock");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_good_superblock_round_trips_and_reseals() {
        let mut sb: [u8; 1024] = include_bytes!("../../tests/fixtures/basic.ext4")[1024..2048]
            .try_into()
            .unwrap();
        let original = sb;
        put_recover_flag(&mut sb, false).unwrap();
        assert_eq!(sb, original);
        put_recover_flag(&mut sb, true).unwrap();
        assert_eq!(sb[0x60], original[0x60] | 4);
        assert_eq!(&sb[..0x60], &original[..0x60]);
        assert_eq!(&sb[0x61..CHECKSUM_AT], &original[0x61..CHECKSUM_AT]);
        crate::journal::map::Volume::parse(&sb).unwrap();
        put_recover_flag(&mut sb, false).unwrap();
        assert_eq!(sb, original);
        assert_eq!(size_of::<crate::superblock::SuperblockWire>(), 1024);
        assert_eq!(
            core::mem::offset_of!(crate::superblock::SuperblockWire, feature_incompat),
            0x60
        );
        assert_eq!(
            core::mem::offset_of!(crate::superblock::SuperblockWire, checksum),
            CHECKSUM_AT
        );
    }

    #[test]
    fn volumes_without_metadata_checksums_preserve_the_checksum_bytes() {
        let mut sb = [0xA5; 1024];
        sb[0x60..0x68].fill(0);
        let mut expected = sb;
        expected[0x60] = 4;
        put_recover_flag(&mut sb, true).unwrap();
        assert_eq!(sb, expected);
    }
}
