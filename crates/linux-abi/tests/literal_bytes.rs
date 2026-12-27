//! Literal-byte fixtures that pin the Linux ABI wire layouts.
//!
//! The fixture bytes are written by hand so a field-order, width, or byte-order
//! change in the `simple_endian` records fails here even if round-trip tests agree
//! with themselves.

#![allow(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::unwrap_used
)]

use ferric_linux_abi::arch::Arch;
use ferric_linux_abi::elf::{
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, NT_GNU_ABI_TAG, note_segment_has_gnu_linux_tag,
    parse_elf64_header, parse_elf64_phdr, scan_note_segment_for_gnu_linux,
};
use ferric_linux_abi::{Abi, AbiConfig, AbiWireError, InvalidAbi};

#[test]
fn abi_config_compact_wire_is_literal_little_endian() {
    let config = AbiConfig::new(Abi::Linux, 0x0102_0304_0506_0708);
    let fixture = [
        0x01, // abi = Linux
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // initial_brk, little-endian
    ];
    assert_eq!(config.to_wire(), fixture);
    assert_eq!(AbiConfig::from_wire(&fixture), Ok(config));

    // The single-byte form has no endian-sensitive field.
    assert_eq!(
        AbiConfig::from_wire(&[0x01]),
        Ok(AbiConfig::new(Abi::Linux, 0))
    );
    assert_eq!(
        AbiConfig::from_wire(&[0x02, 0, 0, 0, 0, 0, 0, 0, 0]),
        Err(AbiWireError::InvalidAbi(InvalidAbi { raw: 2 }))
    );
    assert_eq!(
        AbiConfig::from_wire(&[0x01, 0x02]),
        Err(AbiWireError::InvalidLength { len: 2 })
    );
}

#[test]
fn abi_config_extended_header_is_literal_little_endian() {
    let config = AbiConfig {
        abi: Abi::Linux,
        initial_brk: 0x0102_0304_0506_0708,
        umask: 0o027,
        ns_fd: Some(0x1112_1314_1516_1718),
        cwd_fd: None,
        proc_fd: Some(0x2122_2324_2526_2728),
    };
    let fixture = [
        0x01, // abi = Linux
        0x01, // flag = v2
        0x00, 0x00, // reserved
        0x17, 0x00, 0x00, 0x00, // umask 0o027, little-endian u32
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // initial_brk
        0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, // ns_fd
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // cwd_fd = None sentinel
        0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21, // proc_fd
    ];
    assert_eq!(config.to_extended_header(), fixture);
    assert_eq!(AbiConfig::from_wire_with_cwd(&fixture), Ok((config, None)));

    let mut with_cwd = fixture.to_vec();
    with_cwd.extend_from_slice(b"/home/ferric");
    assert_eq!(
        AbiConfig::from_wire_with_cwd(&with_cwd),
        Ok((config, Some("/home/ferric")))
    );

    let mut masked = fixture;
    masked[4..8].copy_from_slice(&[0xff, 0xff, 0x00, 0x00]);
    let expected = AbiConfig {
        umask: 0o777,
        ..config
    };
    assert_eq!(AbiConfig::from_wire_with_cwd(&masked), Ok((expected, None)));

    let mut bad_flag = fixture;
    bad_flag[1] = 0x02;
    assert_eq!(
        AbiConfig::from_wire_with_cwd(&bad_flag),
        Err(AbiWireError::InvalidFlag { raw: 2 })
    );
}

#[test]
fn elf64_header_fixture_is_literal_little_endian() {
    const HEADER: [u8; 64] = [
        0x7f, b'E', b'L', b'F', 2, 1, 1, 3, 0, 0, 0, 0, 0, 0, 0, 0, // e_ident
        0x02, 0x00, // e_type = ET_EXEC
        0x3e, 0x00, // e_machine = 62 (EM_X86_64)
        0x01, 0x00, 0x00, 0x00, // e_version
        0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, // e_entry
        0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // e_phoff
        0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // e_shoff
        0x04, 0x03, 0x02, 0x01, // e_flags
        0x40, 0x00, // e_ehsize
        0x38, 0x00, // e_phentsize
        0x01, 0x00, // e_phnum
        0x40, 0x00, // e_shentsize
        0x02, 0x00, // e_shnum
        0x03, 0x00, // e_shstrndx
    ];
    assert_eq!(&HEADER[0..4], &ELF_MAGIC);
    assert_eq!(HEADER[4], ELFCLASS64);
    assert_eq!(HEADER[5], ELFDATA2LSB);
    let info = parse_elf64_header(&HEADER).unwrap();
    assert_eq!(info.arch, Arch::X86_64);
    assert_eq!(info.e_type, 2);
    assert_eq!(info.e_entry, 0x1122_3344_5566_7788);
    assert_eq!(info.e_phoff, 64);
    assert_eq!(info.e_phentsize, 56);
    assert_eq!(info.e_phnum, 1);
    assert!(parse_elf64_header(&HEADER[..63]).is_err());
}

#[test]
fn elf64_program_header_fixture_is_literal_little_endian() {
    const PHDR: [u8; 56] = [
        0x04, 0x03, 0x02, 0x01, // p_type
        0x08, 0x07, 0x06, 0x05, // p_flags
        0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, // p_offset
        0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21, // p_vaddr
        0x38, 0x37, 0x36, 0x35, 0x34, 0x33, 0x32, 0x31, // p_paddr
        0x48, 0x47, 0x46, 0x45, 0x44, 0x43, 0x42, 0x41, // p_filesz
        0x58, 0x57, 0x56, 0x55, 0x54, 0x53, 0x52, 0x51, // p_memsz
        0x68, 0x67, 0x66, 0x65, 0x64, 0x63, 0x62, 0x61, // p_align
    ];
    let info = parse_elf64_phdr(&PHDR).unwrap();
    assert_eq!(info.p_type, 0x0102_0304);
    assert_eq!(info.p_flags, 0x0506_0708);
    assert_eq!(info.p_offset, 0x1112_1314_1516_1718);
    assert_eq!(info.p_vaddr, 0x2122_2324_2526_2728);
    assert_eq!(info.p_memsz, 0x5152_5354_5556_5758);
    assert_eq!(info.p_align, 0x6162_6364_6566_6768);
    assert!(parse_elf64_phdr(&PHDR[..55]).is_err());
}

#[test]
fn gnu_note_fixture_pins_note_header_and_abi_tag_descriptor() {
    const NOTE: [u8; 32] = [
        0x04, 0x00, 0x00, 0x00, // n_namesz = 4
        0x10, 0x00, 0x00, 0x00, // n_descsz = 16
        0x01, 0x00, 0x00, 0x00, // n_type = NT_GNU_ABI_TAG
        b'G', b'N', b'U', 0x00, // name "GNU\0"
        0x00, 0x00, 0x00, 0x00, // os = GNU_ABI_OS_LINUX
        0x2a, 0x00, 0x00, 0x00, // major = 42
        0x07, 0x00, 0x00, 0x00, // minor = 7
        0x00, 0x00, 0x00, 0x00, // subminor = 0
    ];
    assert_eq!(NOTE[8], NT_GNU_ABI_TAG as u8);
    assert!(note_segment_has_gnu_linux_tag(&NOTE));
    let found = scan_note_segment_for_gnu_linux(0, NOTE.len() as u64, |off, buf| {
        let start = usize::try_from(off).map_err(|_| ())?;
        let end = start.checked_add(buf.len()).ok_or(())?;
        let src = NOTE.get(start..end).ok_or(())?;
        buf.copy_from_slice(src);
        Ok::<(), ()>(())
    });
    assert!(found);

    // A non-Linux OS tag in the same descriptor layout is rejected.
    let mut non_linux = NOTE;
    non_linux[16] = 3;
    assert!(!note_segment_has_gnu_linux_tag(&non_linux));
}
