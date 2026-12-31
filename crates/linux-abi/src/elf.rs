//! ELF64 ABI classification (Linux vs Redox) and Linux initial process stack /
//! auxiliary vector (`auxv`) definitions.
//!
//! Reference: ELF-64 Object File Format, System V AMD64 ABI §3.4 (Process
//! Initialization), and AAPCS64 Linux ABI.
//!
//! The ELF64 file header, program header, note header, and GNU ABI-tag descriptor
//! are defined once as private `simple_endian` `Endianize` little-endian records
//! and decoded through its no_std `FromSlice` codec.

use core::mem::size_of;

use thiserror::Error;

use crate::Abi;
use crate::arch::Arch;
use crate::wire::record;

/// ELF magic bytes (`\x7fELF`).
pub const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
/// 64-bit ELF class (`ELFCLASS64`).
pub const ELFCLASS64: u8 = 2;
/// Little-endian ELF data encoding (`ELFDATA2LSB`).
pub const ELFDATA2LSB: u8 = 1;
/// `EI_OSABI` value for System V / generic UNIX (`ELFOSABI_NONE`).
pub const ELFOSABI_NONE: u8 = 0;
/// `EI_OSABI` value for GNU/Linux (`ELFOSABI_LINUX`).
pub const ELFOSABI_LINUX: u8 = 3;

/// ELF file type: executable (`ET_EXEC`).
pub const ET_EXEC: u16 = 2;
/// ELF file type: shared object / PIE executable (`ET_DYN`).
pub const ET_DYN: u16 = 3;

/// Program header type for loadable segment (`PT_LOAD`).
pub const PT_LOAD: u32 = 1;
/// Program header type for dynamic interpreter path (`PT_INTERP`).
pub const PT_INTERP: u32 = 3;
/// Program header type for auxiliary note section (`PT_NOTE`).
pub const PT_NOTE: u32 = 4;
/// Program header type for the program header table itself (`PT_PHDR`).
pub const PT_PHDR: u32 = 6;

/// Program header permission flag: executable (`PF_X`).
pub const PF_X: u32 = 0x1;
/// Program header permission flag: writable (`PF_W`).
pub const PF_W: u32 = 0x2;
/// Program header permission flag: readable (`PF_R`).
pub const PF_R: u32 = 0x4;

/// Parsed ELF64 little-endian file header metadata needed by loaders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Elf64HeaderInfo {
    /// Target architecture decoded from `e_machine`.
    pub arch: Arch,
    /// Object type (`ET_EXEC` or `ET_DYN`).
    pub e_type: u16,
    /// Entry virtual address (`e_entry`).
    pub e_entry: u64,
    /// File offset of the program header table (`e_phoff`).
    pub e_phoff: u64,
    /// Size of one program header entry in bytes (`e_phentsize`).
    pub e_phentsize: u16,
    /// Number of program header entries (`e_phnum`).
    pub e_phnum: u16,
}

/// Parsed ELF64 little-endian program header entry (`Elf64_Phdr`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Elf64PhdrInfo {
    /// Segment type (`PT_LOAD`, `PT_INTERP`, `PT_PHDR`, ...).
    pub p_type: u32,
    /// Segment permission flags (`PF_R | PF_W | PF_X`).
    pub p_flags: u32,
    /// Segment file offset (`p_offset`).
    pub p_offset: u64,
    /// Segment virtual address (`p_vaddr`).
    pub p_vaddr: u64,
    /// Size of initialized segment data in the file (`p_filesz`).
    pub p_filesz: u64,
    /// Total segment size in memory (`p_memsz`, `>= p_filesz`).
    pub p_memsz: u64,
    /// Required segment alignment (`p_align`).
    pub p_align: u64,
}

/// Parses and validates an ELF64 little-endian executable header (`ET_EXEC` or
/// `ET_DYN`) for `x86_64` or `aarch64`.
///
/// # Errors
///
/// Returns [`ElfClassifyError`] if the header is truncated, not 64-bit
/// little-endian, or targets an unsupported machine.
pub fn parse_elf64_header(bytes: &[u8]) -> Result<Elf64HeaderInfo, ElfClassifyError> {
    let hdr = Elf64Header::read(bytes).ok_or(ElfClassifyError::InvalidHeader)?;
    if hdr.e_ident.get(..4) != Some(&ELF_MAGIC)
        || hdr.e_ident.get(4) != Some(&ELFCLASS64)
        || hdr.e_ident.get(5) != Some(&ELFDATA2LSB)
    {
        return Err(ElfClassifyError::InvalidHeader);
    }
    let arch = match hdr.e_machine {
        62 => Arch::X86_64,
        183 => Arch::Aarch64,
        machine => return Err(ElfClassifyError::UnsupportedMachine { machine }),
    };
    if hdr.e_phnum > 0 && usize::from(hdr.e_phentsize) < size_of::<Elf64PhdrWire>() {
        return Err(ElfClassifyError::TruncatedProgramHeaders);
    }
    Ok(Elf64HeaderInfo {
        arch,
        e_type: hdr.e_type,
        e_entry: hdr.e_entry,
        e_phoff: hdr.e_phoff,
        e_phentsize: hdr.e_phentsize,
        e_phnum: hdr.e_phnum,
    })
}

/// Parses a single ELF64 little-endian program header from the beginning of
/// `bytes`.
///
/// # Errors
///
/// Returns [`ElfClassifyError::TruncatedProgramHeaders`] if `bytes` is shorter
/// than 56 bytes.
pub fn parse_elf64_phdr(bytes: &[u8]) -> Result<Elf64PhdrInfo, ElfClassifyError> {
    let ph = Elf64Phdr::read(bytes).ok_or(ElfClassifyError::TruncatedProgramHeaders)?;
    Ok(Elf64PhdrInfo {
        p_type: ph.p_type,
        p_flags: ph.p_flags,
        p_offset: ph.p_offset,
        p_vaddr: ph.p_vaddr,
        p_filesz: ph.p_filesz,
        p_memsz: ph.p_memsz,
        p_align: ph.p_align,
    })
}

/// GNU ABI tag note type (`NT_GNU_ABI_TAG`).
pub const NT_GNU_ABI_TAG: u32 = 1;
/// GNU ABI tag OS descriptor meaning Linux (`ELF_NOTE_OS_LINUX`).
pub const GNU_ABI_OS_LINUX: u32 = 0;

record!(
    /// The little-endian 64-byte ELF-64 file header (`Elf64_Ehdr`).
    #[repr(C)]
    Elf64Header,
    Elf64HeaderWire,
    64,
    {
        e_ident: [u8; 16],
        e_type: u16,
        e_machine: u16,
        e_version: u32,
        e_entry: u64,
        e_phoff: u64,
        e_shoff: u64,
        e_flags: u32,
        e_ehsize: u16,
        e_phentsize: u16,
        e_phnum: u16,
        e_shentsize: u16,
        e_shnum: u16,
        e_shstrndx: u16,
    }
);

record!(
    /// The little-endian 56-byte ELF-64 program header (`Elf64_Phdr`).
    #[repr(C)]
    Elf64Phdr,
    Elf64PhdrWire,
    56,
    {
        p_type: u32,
        p_flags: u32,
        p_offset: u64,
        p_vaddr: u64,
        p_paddr: u64,
        p_filesz: u64,
        p_memsz: u64,
        p_align: u64,
    }
);

record!(
    /// The little-endian 12-byte ELF-64 note header (`Elf64_Nhdr`).
    #[repr(C)]
    Elf64Nhdr,
    Elf64NhdrWire,
    12,
    {
        n_namesz: u32,
        n_descsz: u32,
        n_type: u32,
    }
);

record!(
    /// The little-endian 16-byte GNU ABI-tag note descriptor (`NT_GNU_ABI_TAG`).
    #[repr(C)]
    GnuAbiTagDesc,
    GnuAbiTagDescWire,
    16,
    {
        os: u32,
        major: u32,
        minor: u32,
        subminor: u32,
    }
);

/// Reason why [`classify_elf64`] selected [`ElfClassification::abi`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbiEvidence {
    /// `EI_OSABI` was `ELFOSABI_LINUX` (3).
    OsAbiHeader,
    /// `PT_INTERP` named a known Linux dynamic linker (`ld-linux*` or `ld-musl*`).
    LinuxInterpreter,
    /// `PT_NOTE` contained a `GNU` `NT_GNU_ABI_TAG` note with OS tag `0` (Linux).
    GnuLinuxNote,
    /// `PT_INTERP` named Redox's dynamic linker (`ld64.so.1` or `ld.so.1`).
    RedoxInterpreter,
    /// No Linux-specific markers were present; falls back to native [`Abi::Redox`].
    DefaultRedox,
}

/// Result of inspecting an ELF64 image for execution ABI auto-detection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ElfClassification<'a> {
    /// Target CPU architecture decoded from `e_machine`.
    pub arch: Arch,
    /// Selected execution ABI personality.
    pub abi: Abi,
    /// Evidence that determined [`Self::abi`].
    pub evidence: AbiEvidence,
    /// Optional `PT_INTERP` dynamic linker path (without trailing NUL).
    pub interpreter: Option<&'a str>,
    /// ELF entry virtual address (`e_entry`).
    pub entry: u64,
    /// Program header count (`e_phnum`).
    pub phnum: u16,
}

/// Errors returned while classifying an ELF64 executable image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum ElfClassifyError {
    /// Buffer is too short or does not start with `\x7fELF`.
    #[error("not a valid ELF64 little-endian header")]
    InvalidHeader,
    /// ELF `e_machine` is neither `EM_X86_64` nor `EM_AARCH64`.
    #[error("unsupported ELF machine {machine}")]
    UnsupportedMachine {
        /// The raw `e_machine` field.
        machine: u16,
    },
    /// Program header table extends past the provided image slice.
    #[error("ELF program header table is truncated or out of bounds")]
    TruncatedProgramHeaders,
}

/// Inspects an ELF64 little-endian binary image and determines whether it
/// targets Ferric's Linux ABI or native Redox ABI.
///
/// Detection precedence:
/// 1. `PT_INTERP` path: `/lib64/ld-linux-x86-64.so.2`, `/lib/ld-linux-aarch64.so.1`,
///    or any `ld-linux*` / `ld-musl*` basename selects [`Abi::Linux`];
///    Redox's `/usr/lib/ld64.so.1` or `ld.so.1` selects [`Abi::Redox`].
/// 2. `EI_OSABI == ELFOSABI_LINUX` selects [`Abi::Linux`].
/// 3. `PT_NOTE` `GNU\0` `NT_GNU_ABI_TAG` with `os == 0` (Linux) selects
///    [`Abi::Linux`].
/// 4. Otherwise defaults to [`Abi::Redox`].
///
/// # Errors
///
/// Returns [`ElfClassifyError`] if the ELF64 header is malformed, not 64-bit
/// little-endian, targets an unsupported machine, or has out-of-bounds program
/// headers.
pub fn classify_elf64(image: &[u8]) -> Result<ElfClassification<'_>, ElfClassifyError> {
    let hdr = Elf64Header::read(image).ok_or(ElfClassifyError::InvalidHeader)?;
    if hdr.e_ident.get(..4) != Some(&ELF_MAGIC)
        || hdr.e_ident.get(4) != Some(&ELFCLASS64)
        || hdr.e_ident.get(5) != Some(&ELFDATA2LSB)
    {
        return Err(ElfClassifyError::InvalidHeader);
    }

    let arch = match hdr.e_machine {
        62 => Arch::X86_64,
        183 => Arch::Aarch64,
        machine => return Err(ElfClassifyError::UnsupportedMachine { machine }),
    };

    let osabi = hdr.e_ident.get(7).copied().unwrap_or(ELFOSABI_NONE);
    let mut interpreter: Option<&str> = None;
    let mut has_gnu_linux_note = false;

    if hdr.e_phnum > 0 {
        let phoff =
            usize::try_from(hdr.e_phoff).map_err(|_| ElfClassifyError::TruncatedProgramHeaders)?;
        let phentsize = usize::from(hdr.e_phentsize);
        if phentsize < size_of::<Elf64PhdrWire>() {
            return Err(ElfClassifyError::TruncatedProgramHeaders);
        }
        let phnum = usize::from(hdr.e_phnum);
        let table_len = phentsize
            .checked_mul(phnum)
            .ok_or(ElfClassifyError::TruncatedProgramHeaders)?;
        let table_end = phoff
            .checked_add(table_len)
            .ok_or(ElfClassifyError::TruncatedProgramHeaders)?;
        if table_end > image.len() {
            return Err(ElfClassifyError::TruncatedProgramHeaders);
        }

        for idx in 0..phnum {
            let entry_off = phoff
                .checked_add(
                    idx.checked_mul(phentsize)
                        .ok_or(ElfClassifyError::TruncatedProgramHeaders)?,
                )
                .ok_or(ElfClassifyError::TruncatedProgramHeaders)?;
            let ph = Elf64Phdr::read(
                image
                    .get(entry_off..)
                    .ok_or(ElfClassifyError::TruncatedProgramHeaders)?,
            )
            .ok_or(ElfClassifyError::TruncatedProgramHeaders)?;

            if ph.p_type == PT_INTERP {
                if let Some(seg) = segment_slice(image, ph.p_offset, ph.p_filesz) {
                    let trimmed = seg.split(|&b| b == 0).next().unwrap_or(seg);
                    if let Ok(path) = core::str::from_utf8(trimmed) {
                        interpreter = Some(path);
                    }
                }
            } else if ph.p_type == PT_NOTE
                && let Some(seg) = segment_slice(image, ph.p_offset, ph.p_filesz)
                && note_segment_has_gnu_linux_tag(seg)
            {
                has_gnu_linux_note = true;
            }
        }
    }

    let (abi, evidence) = select_elf_abi(osabi, interpreter, has_gnu_linux_note);

    Ok(ElfClassification {
        arch,
        abi,
        evidence,
        interpreter,
        entry: hdr.e_entry,
        phnum: hdr.e_phnum,
    })
}

fn segment_slice(image: &[u8], offset: u64, filesz: u64) -> Option<&[u8]> {
    let off = usize::try_from(offset).ok()?;
    let len = usize::try_from(filesz).ok()?;
    let end = off.checked_add(len)?;
    image.get(off..end)
}

fn align_up_4(v: usize) -> Option<usize> {
    v.checked_add(3).map(|n| n & !3)
}

/// Inspects a `PT_NOTE` segment payload and returns `true` if it contains a
/// `GNU\0` `NT_GNU_ABI_TAG` note identifying Linux (`os == 0`).
pub fn note_segment_has_gnu_linux_tag(mut seg: &[u8]) -> bool {
    while let Some(nhdr) = Elf64Nhdr::read(seg) {
        let Some(rest) = seg.get(size_of::<Elf64NhdrWire>()..) else {
            break;
        };
        let namesz = nhdr.n_namesz as usize;
        let descsz = nhdr.n_descsz as usize;
        let Some(aligned_name) = align_up_4(namesz) else {
            break;
        };
        let Some(aligned_desc) = align_up_4(descsz) else {
            break;
        };
        let Some(name_bytes) = rest.get(..namesz) else {
            break;
        };
        let Some(after_name) = rest.get(aligned_name..) else {
            break;
        };
        let Some(desc_bytes) = after_name.get(..descsz) else {
            break;
        };
        if nhdr.n_type == NT_GNU_ABI_TAG
            && name_bytes == b"GNU\0"
            && let Some(tag) = GnuAbiTagDesc::read(desc_bytes)
            && tag.os == GNU_ABI_OS_LINUX
        {
            return true;
        }
        let Some(next) = after_name.get(aligned_desc..) else {
            break;
        };
        seg = next;
    }
    false
}

/// Scans a `PT_NOTE` segment incrementally using `read_at(offset, buf)` and
/// returns `true` if any note is a `GNU\0` `NT_GNU_ABI_TAG` identifying Linux
/// (`os == 0`).
///
/// Uses fixed stack buffers so arbitrarily large note segments (for example,
/// a non-GNU note larger than 4 KiB preceding the GNU ABI note) are scanned
/// completely without heap allocation.
pub fn scan_note_segment_for_gnu_linux<E>(
    seg_offset: u64,
    seg_filesz: u64,
    mut read_at: impl FnMut(u64, &mut [u8]) -> Result<(), E>,
) -> bool {
    const HDR_LEN: usize = size_of::<Elf64NhdrWire>();
    const DESC_LEN: usize = size_of::<GnuAbiTagDescWire>();

    let Some(seg_end) = seg_offset.checked_add(seg_filesz) else {
        return false;
    };
    let mut pos = seg_offset;
    let mut hdr_buf = [0u8; HDR_LEN];
    while pos
        .checked_add(HDR_LEN as u64)
        .is_some_and(|e| e <= seg_end)
    {
        if read_at(pos, &mut hdr_buf).is_err() {
            break;
        }
        let Some(nhdr) = Elf64Nhdr::read(&hdr_buf) else {
            break;
        };
        let aligned_name = u64::from(nhdr.n_namesz).next_multiple_of(4);
        let aligned_desc = u64::from(nhdr.n_descsz).next_multiple_of(4);
        let Some(name_off) = pos.checked_add(HDR_LEN as u64) else {
            break;
        };
        let Some(desc_off) = name_off.checked_add(aligned_name) else {
            break;
        };
        let Some(next_pos) = desc_off.checked_add(aligned_desc) else {
            break;
        };
        if next_pos > seg_end {
            break;
        }
        if nhdr.n_type == NT_GNU_ABI_TAG
            && nhdr.n_namesz == 4
            && (nhdr.n_descsz as usize) >= DESC_LEN
        {
            let mut name_buf = [0u8; 4];
            let mut desc_buf = [0u8; DESC_LEN];
            if read_at(name_off, &mut name_buf).is_ok()
                && name_buf == *b"GNU\0"
                && read_at(desc_off, &mut desc_buf).is_ok()
                && let Some(tag) = GnuAbiTagDesc::read(&desc_buf)
                && tag.os == GNU_ABI_OS_LINUX
            {
                return true;
            }
        }
        pos = next_pos;
    }
    false
}

/// Returns `true` if `path` names a Linux dynamic linker (`ld-linux*` or
/// `ld-musl*`).
pub fn is_linux_interpreter(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    base.starts_with("ld-linux") || base.starts_with("ld-musl")
}

/// Returns `true` if `path` names Redox's dynamic linker (`ld64.so.1` or
/// `ld.so.1`).
pub fn is_redox_interpreter(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    base == "ld64.so.1" || base == "ld.so.1"
}

/// Determines the execution [`Abi`] from incremental ELF64 loader metadata
/// (`EI_OSABI`, optional `PT_INTERP` path, and whether a `PT_NOTE` GNU Linux
/// ABI tag was seen).
pub fn select_elf_abi(
    osabi: u8,
    interpreter: Option<&str>,
    has_gnu_linux_note: bool,
) -> (Abi, AbiEvidence) {
    if let Some(interp) = interpreter {
        if is_linux_interpreter(interp) {
            (Abi::Linux, AbiEvidence::LinuxInterpreter)
        } else if is_redox_interpreter(interp) {
            (Abi::Redox, AbiEvidence::RedoxInterpreter)
        } else if osabi == ELFOSABI_LINUX {
            (Abi::Linux, AbiEvidence::OsAbiHeader)
        } else if has_gnu_linux_note {
            (Abi::Linux, AbiEvidence::GnuLinuxNote)
        } else {
            (Abi::Redox, AbiEvidence::DefaultRedox)
        }
    } else if osabi == ELFOSABI_LINUX {
        (Abi::Linux, AbiEvidence::OsAbiHeader)
    } else if has_gnu_linux_note {
        (Abi::Linux, AbiEvidence::GnuLinuxNote)
    } else {
        (Abi::Redox, AbiEvidence::DefaultRedox)
    }
}

/// Standard Linux ELF auxiliary vector (`auxv`) keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u64)]
pub enum AuxvType {
    /// End of auxiliary vector (`AT_NULL`).
    Null = 0,
    /// Program headers for program (`AT_PHDR`).
    Phdr = 3,
    /// Size of program header entry (`AT_PHENT`).
    Phent = 4,
    /// Number of program headers (`AT_PHNUM`).
    Phnum = 5,
    /// System page size (`AT_PAGESZ`).
    Pagesz = 6,
    /// Base address of interpreter (`AT_BASE`).
    Base = 7,
    /// Flags (`AT_FLAGS`).
    Flags = 8,
    /// Entry point of program (`AT_ENTRY`).
    Entry = 9,
    /// Real UID (`AT_UID`).
    Uid = 11,
    /// Effective UID (`AT_EUID`).
    Euid = 12,
    /// Real GID (`AT_GID`).
    Gid = 13,
    /// Effective GID (`AT_EGID`).
    Egid = 14,
    /// Hardware capability bitmask (`AT_HWCAP`).
    Hwcap = 16,
    /// Clock ticks per second (`AT_CLKTCK`).
    Clktck = 17,
    /// Secure mode boolean (`AT_SECURE`).
    Secure = 23,
    /// Address of 16 random bytes (`AT_RANDOM`).
    Random = 25,
    /// Pathname of executed file (`AT_EXECFN`).
    Execfn = 31,
}

/// One `(type, value)` pair in a Linux ELF auxiliary vector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct AuxvEntry {
    /// Auxiliary vector key (`AT_*`).
    pub kind: u64,
    /// Associated value or user-space pointer.
    pub value: u64,
}

impl AuxvEntry {
    /// Constructs an auxiliary vector entry from a typed [`AuxvType`].
    pub const fn new(kind: AuxvType, value: u64) -> Self {
        Self {
            kind: kind as u64,
            value,
        }
    }
}

/// Inputs used to construct a 16-byte-aligned Linux initial user stack.
#[cfg(feature = "alloc")]
#[derive(Clone, Debug)]
pub struct InitialStackSpec<'a> {
    /// Top (highest) address of the user stack mapping (must be 16-byte aligned).
    pub stack_top: u64,
    /// Program arguments (`argv`).
    pub argv: &'a [&'a str],
    /// Environment variables (`envp`).
    pub envp: &'a [&'a str],
    /// Auxiliary vector entries excluding `AT_RANDOM`, optional `AT_EXECFN`,
    /// and `AT_NULL`, which are appended automatically.
    pub auxv: &'a [AuxvEntry],
    /// 16 random bytes exposed via `AT_RANDOM`.
    pub random_bytes: [u8; 16],
    /// Optional executed pathname exposed via `AT_EXECFN`.
    pub execfn: Option<&'a str>,
}

/// Serialized Linux initial stack image ready to be copied to `[sp..stack_top]`.
#[cfg(feature = "alloc")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltInitialStack {
    /// Initial user stack pointer (`rsp` / `sp`), guaranteed 16-byte aligned.
    pub sp: u64,
    /// Contiguous bytes covering `[sp..stack_top]`.
    pub bytes: alloc::vec::Vec<u8>,
}

/// Error returned when [`build_initial_stack`] receives an unaligned or
/// overflowing stack layout.
#[cfg(feature = "alloc")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum StackBuildError {
    /// `stack_top` was not 16-byte aligned.
    #[error("stack_top {stack_top:#x} is not 16-byte aligned")]
    UnalignedStackTop {
        /// The supplied stack top address.
        stack_top: u64,
    },
    /// Computing stack addresses underflowed or overflowed.
    #[error("initial stack size exceeds stack_top address space")]
    AddressUnderflow,
}

/// Builds a System V AMD64 / AAPCS64 Linux initial process stack containing
/// `argc`, `argv`, `envp`, `auxv` (with `AT_RANDOM` and terminating `AT_NULL`),
/// and the referenced NUL-terminated string/random payloads.
///
/// The returned `sp` is guaranteed 16-byte aligned as required by both the
/// System V AMD64 ABI and AAPCS64.
///
/// # Errors
///
/// Returns [`StackBuildError`] if `stack_top` is not 16-byte aligned or the
/// serialized payload exceeds `stack_top`.
#[cfg(feature = "alloc")]
pub fn build_initial_stack(
    spec: &InitialStackSpec<'_>,
) -> Result<BuiltInitialStack, StackBuildError> {
    use alloc::vec;
    use alloc::vec::Vec;

    if spec.stack_top & 0xf != 0 {
        return Err(StackBuildError::UnalignedStackTop {
            stack_top: spec.stack_top,
        });
    }

    // 1. Lay out high-address payload (AT_RANDOM + argv strings + envp strings)
    //    growing downward from stack_top.
    let mut payload: Vec<(u64, &[u8])> = Vec::new();
    let mut cursor = spec.stack_top;

    fn push_down<'b>(
        cursor: &mut u64,
        payload: &mut Vec<(u64, &'b [u8])>,
        data: &'b [u8],
    ) -> Result<u64, StackBuildError> {
        let len = u64::try_from(data.len()).map_err(|_| StackBuildError::AddressUnderflow)?;
        *cursor = cursor
            .checked_sub(len)
            .ok_or(StackBuildError::AddressUnderflow)?;
        payload.push((*cursor, data));
        Ok(*cursor)
    }

    let random_va = push_down(&mut cursor, &mut payload, &spec.random_bytes)?;

    let execfn_va = if let Some(execfn) = spec.execfn {
        let _nul = push_down(&mut cursor, &mut payload, &[0])?;
        Some(push_down(&mut cursor, &mut payload, execfn.as_bytes())?)
    } else {
        None
    };

    let mut envp_vas = Vec::with_capacity(spec.envp.len());
    for s in spec.envp.iter().rev() {
        let _nul = push_down(&mut cursor, &mut payload, &[0])?;
        let va = push_down(&mut cursor, &mut payload, s.as_bytes())?;
        envp_vas.push(va);
    }
    envp_vas.reverse();

    let mut argv_vas = Vec::with_capacity(spec.argv.len());
    for s in spec.argv.iter().rev() {
        let _nul = push_down(&mut cursor, &mut payload, &[0])?;
        let va = push_down(&mut cursor, &mut payload, s.as_bytes())?;
        argv_vas.push(va);
    }
    argv_vas.reverse();

    // 2. Count the 64-bit words below the string payload:
    //    argc (1) + argv (N + 1) + envp (M + 1) + auxv ((K + 2 + has_execfn) * 2).
    let extra_aux = if execfn_va.is_some() { 3usize } else { 2usize };
    let aux_count = spec
        .auxv
        .len()
        .checked_add(extra_aux)
        .ok_or(StackBuildError::AddressUnderflow)?;
    let word_count = 1usize
        .checked_add(argv_vas.len())
        .and_then(|n| n.checked_add(1))
        .and_then(|n| n.checked_add(envp_vas.len()))
        .and_then(|n| n.checked_add(1))
        .and_then(|n| n.checked_add(aux_count.checked_mul(2)?))
        .ok_or(StackBuildError::AddressUnderflow)?;

    let table_bytes = u64::try_from(
        word_count
            .checked_mul(8)
            .ok_or(StackBuildError::AddressUnderflow)?,
    )
    .map_err(|_| StackBuildError::AddressUnderflow)?;

    // Align `sp` downward to 16 bytes so `sp` points directly to `argc`.
    let raw_sp = (cursor & !0xf)
        .checked_sub(table_bytes)
        .ok_or(StackBuildError::AddressUnderflow)?;
    let sp = raw_sp & !0xf;

    let total_len = usize::try_from(
        spec.stack_top
            .checked_sub(sp)
            .ok_or(StackBuildError::AddressUnderflow)?,
    )
    .map_err(|_| StackBuildError::AddressUnderflow)?;

    let mut bytes = vec![0u8; total_len];

    // Write the pointer/auxv words starting at offset 0 (which maps to `sp`).
    let mut off = 0usize;
    let mut write_u64 = |val: u64| -> Result<(), StackBuildError> {
        let end = off
            .checked_add(8)
            .ok_or(StackBuildError::AddressUnderflow)?;
        let dst = bytes
            .get_mut(off..end)
            .ok_or(StackBuildError::AddressUnderflow)?;
        dst.copy_from_slice(&val.to_ne_bytes());
        off = end;
        Ok(())
    };

    let argc = u64::try_from(argv_vas.len()).map_err(|_| StackBuildError::AddressUnderflow)?;
    write_u64(argc)?;
    for va in &argv_vas {
        write_u64(*va)?;
    }
    write_u64(0)?;
    for va in &envp_vas {
        write_u64(*va)?;
    }
    write_u64(0)?;
    for entry in spec.auxv {
        write_u64(entry.kind)?;
        write_u64(entry.value)?;
    }
    write_u64(AuxvType::Random as u64)?;
    write_u64(random_va)?;
    if let Some(va) = execfn_va {
        write_u64(AuxvType::Execfn as u64)?;
        write_u64(va)?;
    }
    write_u64(AuxvType::Null as u64)?;
    write_u64(0)?;

    // Copy string & AT_RANDOM bytes at their exact offsets from `sp`.
    for (va, data) in payload {
        let rel = usize::try_from(
            va.checked_sub(sp)
                .ok_or(StackBuildError::AddressUnderflow)?,
        )
        .map_err(|_| StackBuildError::AddressUnderflow)?;
        let end = rel
            .checked_add(data.len())
            .ok_or(StackBuildError::AddressUnderflow)?;
        let dst = bytes
            .get_mut(rel..end)
            .ok_or(StackBuildError::AddressUnderflow)?;
        dst.copy_from_slice(data);
    }

    Ok(BuiltInitialStack { sp, bytes })
}

#[cfg(test)]
#[allow(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::unwrap_used
)]
mod tests {
    extern crate alloc;

    use super::*;

    use core::mem::offset_of;

    fn make_elf64(machine: u16, osabi: u8, phdrs: &[(u32, &[u8])]) -> alloc::vec::Vec<u8> {
        let mut e_ident = [0u8; 16];
        e_ident[0..4].copy_from_slice(&ELF_MAGIC);
        e_ident[4] = ELFCLASS64;
        e_ident[5] = ELFDATA2LSB;
        e_ident[6] = 1; // EV_CURRENT
        e_ident[7] = osabi;
        let has_phdrs = !phdrs.is_empty();
        let header = Elf64Header {
            e_ident,
            e_type: ET_EXEC,
            e_machine: machine,
            e_version: 0,
            e_entry: 0x401000,
            e_phoff: if has_phdrs { 64 } else { 0 },
            e_shoff: 0,
            e_flags: 0,
            e_ehsize: 0,
            e_phentsize: if has_phdrs { 56 } else { 0 },
            e_phnum: phdrs.len() as u16,
            e_shentsize: 0,
            e_shnum: 0,
            e_shstrndx: 0,
        };
        let mut out = alloc::vec::Vec::new();
        out.extend_from_slice(&header.bytes());

        let ph_table_end = 64 + phdrs.len() * 56;
        out.resize(ph_table_end, 0);
        for (i, (ptype, payload)) in phdrs.iter().enumerate() {
            let payload_off = out.len() as u64;
            out.extend_from_slice(payload);
            let off = 64 + i * 56;
            let phdr = Elf64Phdr {
                p_type: *ptype,
                p_flags: 0,
                p_offset: payload_off,
                p_vaddr: 0,
                p_paddr: 0,
                p_filesz: payload.len() as u64,
                p_memsz: payload.len() as u64,
                p_align: 0,
            };
            out[off..off + 56].copy_from_slice(&phdr.bytes());
        }
        out
    }

    fn gnu_abi_note(major: u32, minor: u32, subminor: u32) -> alloc::vec::Vec<u8> {
        let mut note = alloc::vec::Vec::new();
        note.extend_from_slice(
            &Elf64Nhdr {
                n_namesz: 4,
                n_descsz: 16,
                n_type: NT_GNU_ABI_TAG,
            }
            .bytes(),
        );
        note.extend_from_slice(b"GNU\0");
        note.extend_from_slice(
            &GnuAbiTagDesc {
                os: GNU_ABI_OS_LINUX,
                major,
                minor,
                subminor,
            }
            .bytes(),
        );
        note
    }

    #[test]
    fn elf64_wire_records_pin_offsets_and_literal_bytes() {
        assert_eq!(offset_of!(Elf64HeaderWire, e_ident), 0);
        assert_eq!(offset_of!(Elf64HeaderWire, e_type), 16);
        assert_eq!(offset_of!(Elf64HeaderWire, e_machine), 18);
        assert_eq!(offset_of!(Elf64HeaderWire, e_version), 20);
        assert_eq!(offset_of!(Elf64HeaderWire, e_entry), 24);
        assert_eq!(offset_of!(Elf64HeaderWire, e_phoff), 32);
        assert_eq!(offset_of!(Elf64HeaderWire, e_shoff), 40);
        assert_eq!(offset_of!(Elf64HeaderWire, e_flags), 48);
        assert_eq!(offset_of!(Elf64HeaderWire, e_ehsize), 52);
        assert_eq!(offset_of!(Elf64HeaderWire, e_phentsize), 54);
        assert_eq!(offset_of!(Elf64HeaderWire, e_phnum), 56);
        assert_eq!(offset_of!(Elf64HeaderWire, e_shentsize), 58);
        assert_eq!(offset_of!(Elf64HeaderWire, e_shnum), 60);
        assert_eq!(offset_of!(Elf64HeaderWire, e_shstrndx), 62);

        let header = [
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
        let parsed = Elf64Header::read(&header).unwrap();
        assert_eq!(parsed.e_ident[4], ELFCLASS64);
        assert_eq!(parsed.e_type, ET_EXEC);
        assert_eq!(parsed.e_machine, 62);
        assert_eq!(parsed.e_version, 1);
        assert_eq!(parsed.e_entry, 0x1122_3344_5566_7788);
        assert_eq!(parsed.e_phoff, 64);
        assert_eq!(parsed.e_shoff, 0x100);
        assert_eq!(parsed.e_flags, 0x0102_0304);
        assert_eq!(
            (parsed.e_ehsize, parsed.e_phentsize, parsed.e_phnum),
            (64, 56, 1)
        );
        assert_eq!(
            (parsed.e_shentsize, parsed.e_shnum, parsed.e_shstrndx),
            (64, 2, 3)
        );
        assert_eq!(parsed.bytes(), header);
        assert!(Elf64Header::read(&header[..63]).is_none());
        let info = parse_elf64_header(&header).unwrap();
        assert_eq!(info.arch, Arch::X86_64);
        assert_eq!(info.e_entry, 0x1122_3344_5566_7788);

        assert_eq!(offset_of!(Elf64PhdrWire, p_type), 0);
        assert_eq!(offset_of!(Elf64PhdrWire, p_flags), 4);
        assert_eq!(offset_of!(Elf64PhdrWire, p_offset), 8);
        assert_eq!(offset_of!(Elf64PhdrWire, p_vaddr), 16);
        assert_eq!(offset_of!(Elf64PhdrWire, p_paddr), 24);
        assert_eq!(offset_of!(Elf64PhdrWire, p_filesz), 32);
        assert_eq!(offset_of!(Elf64PhdrWire, p_memsz), 40);
        assert_eq!(offset_of!(Elf64PhdrWire, p_align), 48);

        let phdr = [
            0x04, 0x03, 0x02, 0x01, // p_type
            0x08, 0x07, 0x06, 0x05, // p_flags
            0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, // p_offset
            0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21, // p_vaddr
            0x38, 0x37, 0x36, 0x35, 0x34, 0x33, 0x32, 0x31, // p_paddr
            0x48, 0x47, 0x46, 0x45, 0x44, 0x43, 0x42, 0x41, // p_filesz
            0x58, 0x57, 0x56, 0x55, 0x54, 0x53, 0x52, 0x51, // p_memsz
            0x68, 0x67, 0x66, 0x65, 0x64, 0x63, 0x62, 0x61, // p_align
        ];
        let parsed = Elf64Phdr::read(&phdr).unwrap();
        assert_eq!(parsed.p_type, 0x0102_0304);
        assert_eq!(parsed.p_flags, 0x0506_0708);
        assert_eq!(parsed.p_offset, 0x1112_1314_1516_1718);
        assert_eq!(parsed.p_vaddr, 0x2122_2324_2526_2728);
        assert_eq!(parsed.p_paddr, 0x3132_3334_3536_3738);
        assert_eq!(parsed.p_filesz, 0x4142_4344_4546_4748);
        assert_eq!(parsed.p_memsz, 0x5152_5354_5556_5758);
        assert_eq!(parsed.p_align, 0x6162_6364_6566_6768);
        assert_eq!(parsed.bytes(), phdr);
        assert!(Elf64Phdr::read(&phdr[..55]).is_none());
        let info = parse_elf64_phdr(&phdr).unwrap();
        assert_eq!(info.p_type, 0x0102_0304);
        assert_eq!(info.p_align, 0x6162_6364_6566_6768);

        assert_eq!(offset_of!(Elf64NhdrWire, n_namesz), 0);
        assert_eq!(offset_of!(Elf64NhdrWire, n_descsz), 4);
        assert_eq!(offset_of!(Elf64NhdrWire, n_type), 8);
        let nhdr = [
            0x04, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        ];
        let parsed = Elf64Nhdr::read(&nhdr).unwrap();
        assert_eq!(parsed.n_namesz, 4);
        assert_eq!(parsed.n_descsz, 16);
        assert_eq!(parsed.n_type, NT_GNU_ABI_TAG);
        assert_eq!(parsed.bytes(), nhdr);
        assert!(Elf64Nhdr::read(&nhdr[..11]).is_none());

        assert_eq!(offset_of!(GnuAbiTagDescWire, os), 0);
        assert_eq!(offset_of!(GnuAbiTagDescWire, major), 4);
        assert_eq!(offset_of!(GnuAbiTagDescWire, minor), 8);
        assert_eq!(offset_of!(GnuAbiTagDescWire, subminor), 12);
        let desc = [
            0x00, 0x00, 0x00, 0x00, // os = GNU_ABI_OS_LINUX
            0x44, 0x33, 0x22, 0x11, // major
            0x88, 0x77, 0x66, 0x55, // minor
            0xcc, 0xbb, 0xaa, 0x99, // subminor
        ];
        let parsed = GnuAbiTagDesc::read(&desc).unwrap();
        assert_eq!(parsed.os, GNU_ABI_OS_LINUX);
        assert_eq!(parsed.major, 0x1122_3344);
        assert_eq!(parsed.minor, 0x5566_7788);
        assert_eq!(parsed.subminor, 0x99aa_bbcc);
        assert_eq!(parsed.bytes(), desc);
        assert!(GnuAbiTagDesc::read(&desc[..15]).is_none());
    }

    #[test]
    fn classifies_linux_dynamic_interpreters_for_x86_64_and_aarch64() {
        let x_elf = make_elf64(
            62,
            ELFOSABI_NONE,
            &[(PT_INTERP, b"/lib64/ld-linux-x86-64.so.2\0")],
        );
        let cls = classify_elf64(&x_elf).unwrap();
        assert_eq!(cls.arch, Arch::X86_64);
        assert_eq!(cls.abi, Abi::Linux);
        assert_eq!(cls.evidence, AbiEvidence::LinuxInterpreter);
        assert_eq!(cls.interpreter, Some("/lib64/ld-linux-x86-64.so.2"));

        let a_elf = make_elf64(
            183,
            ELFOSABI_NONE,
            &[(PT_INTERP, b"/lib/ld-linux-aarch64.so.1\0")],
        );
        let cls = classify_elf64(&a_elf).unwrap();
        assert_eq!(cls.arch, Arch::Aarch64);
        assert_eq!(cls.abi, Abi::Linux);
        assert_eq!(cls.evidence, AbiEvidence::LinuxInterpreter);

        let musl_elf = make_elf64(
            62,
            ELFOSABI_NONE,
            &[(PT_INTERP, b"/lib/ld-musl-x86_64.so.1\0")],
        );
        let cls = classify_elf64(&musl_elf).unwrap();
        assert_eq!(cls.abi, Abi::Linux);
        assert_eq!(cls.evidence, AbiEvidence::LinuxInterpreter);
    }

    #[test]
    fn classifies_static_linux_via_osabi_and_gnu_abi_note() {
        let osabi_elf = make_elf64(62, ELFOSABI_LINUX, &[]);
        let cls = classify_elf64(&osabi_elf).unwrap();
        assert_eq!(cls.abi, Abi::Linux);
        assert_eq!(cls.evidence, AbiEvidence::OsAbiHeader);

        // GNU ABI note: namesz=4, descsz=16, type=1, name="GNU\0", desc=[0, 6, 12, 0]
        let note = gnu_abi_note(6, 12, 0);
        let note_elf = make_elf64(183, ELFOSABI_NONE, &[(PT_NOTE, &note)]);
        let cls = classify_elf64(&note_elf).unwrap();
        assert_eq!(cls.arch, Arch::Aarch64);
        assert_eq!(cls.abi, Abi::Linux);
        assert_eq!(cls.evidence, AbiEvidence::GnuLinuxNote);
    }

    #[test]
    fn incremental_note_scan_finds_gnu_linux_tag_past_4kib() {
        let mut seg = alloc::vec::Vec::new();
        // Leading 4096-byte non-GNU note.
        seg.extend_from_slice(
            &Elf64Nhdr {
                n_namesz: 4,
                n_descsz: 4096,
                n_type: 99,
            }
            .bytes(),
        );
        seg.extend_from_slice(b"PAD\0");
        seg.resize(seg.len() + 4096, 0xaa);

        // Trailing GNU Linux ABI note past 4 KiB.
        seg.extend_from_slice(&gnu_abi_note(6, 12, 0));

        let found = scan_note_segment_for_gnu_linux(0, seg.len() as u64, |off, buf| {
            let start = usize::try_from(off).map_err(|_| ())?;
            let end = start.checked_add(buf.len()).ok_or(())?;
            let src = seg.get(start..end).ok_or(())?;
            buf.copy_from_slice(src);
            Ok::<(), ()>(())
        });
        assert!(found);
    }

    #[test]
    fn classifies_redox_dynamic_and_default_binaries_as_redox() {
        let redox_dyn = make_elf64(62, ELFOSABI_NONE, &[(PT_INTERP, b"/usr/lib/ld64.so.1\0")]);
        let cls = classify_elf64(&redox_dyn).unwrap();
        assert_eq!(cls.abi, Abi::Redox);
        assert_eq!(cls.evidence, AbiEvidence::RedoxInterpreter);

        let plain = make_elf64(62, ELFOSABI_NONE, &[]);
        let cls = classify_elf64(&plain).unwrap();
        assert_eq!(cls.abi, Abi::Redox);
        assert_eq!(cls.evidence, AbiEvidence::DefaultRedox);
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn initial_stack_is_16_byte_aligned_and_readable() {
        let stack_top = 0x7fff_ffff_f000_u64;
        let built = build_initial_stack(&InitialStackSpec {
            stack_top,
            argv: &["/bin/hello", "--flag"],
            envp: &["PATH=/usr/bin", "HOME=/root"],
            auxv: &[
                AuxvEntry::new(AuxvType::Pagesz, 4096),
                AuxvEntry::new(AuxvType::Entry, 0x401000),
            ],
            random_bytes: [0x5a; 16],
            execfn: Some("/usr/local/bin/hello"),
        })
        .unwrap();

        assert_eq!(built.sp & 0xf, 0);
        assert_eq!(built.sp + built.bytes.len() as u64, stack_top);

        let read_word = |idx: usize| -> u64 {
            let off = idx * 8;
            u64::from_ne_bytes(built.bytes[off..off + 8].try_into().unwrap())
        };
        assert_eq!(read_word(0), 2); // argc
        let argv0_va = read_word(1);
        let argv1_va = read_word(2);
        assert_eq!(read_word(3), 0); // argv terminator
        let env0_va = read_word(4);
        assert_eq!(read_word(6), 0); // envp terminator
        assert_eq!(read_word(7), AuxvType::Pagesz as u64);
        assert_eq!(read_word(8), 4096);
        assert_eq!(read_word(9), AuxvType::Entry as u64);
        assert_eq!(read_word(10), 0x401000);
        assert_eq!(read_word(11), AuxvType::Random as u64);
        let rand_va = read_word(12);
        assert_eq!(read_word(13), AuxvType::Execfn as u64);
        let execfn_va = read_word(14);
        assert_eq!(read_word(15), AuxvType::Null as u64);
        assert_eq!(read_word(16), 0);

        let read_cstr = |va: u64| -> &str {
            let rel = (va - built.sp) as usize;
            let end = built.bytes[rel..].iter().position(|&b| b == 0).unwrap();
            core::str::from_utf8(&built.bytes[rel..rel + end]).unwrap()
        };
        assert_eq!(read_cstr(argv0_va), "/bin/hello");
        assert_eq!(read_cstr(argv1_va), "--flag");
        assert_eq!(read_cstr(env0_va), "PATH=/usr/bin");
        assert_eq!(read_cstr(execfn_va), "/usr/local/bin/hello");
        let rand_rel = (rand_va - built.sp) as usize;
        assert_eq!(&built.bytes[rand_rel..rand_rel + 16], &[0x5a; 16]);
    }
}
