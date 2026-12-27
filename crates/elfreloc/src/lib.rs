//! Moves a statically linked x86_64 ELF image to a new base address, using the
//! relocations the linker kept with `--emit-relocs`.
//!
//! The Ferric Oxide bootloader uses this to load the kernel at a random
//! address (kernel image KASLR). The kernel is linked at a fixed address
//! (`-mcmodel=kernel`, not position independent), so its code holds absolute
//! addresses. Linking with `--emit-relocs` keeps every relocation the linker
//! resolved in `.rela.*` sections of the final file, and this crate replays
//! them for a slide: every allocated section moves by the same amount, so
//!
//! - an absolute reference (`R_X86_64_64`, `R_X86_64_32S`, `R_X86_64_32`) to
//!   something inside the image gains the slide, and one to an absolute
//!   symbol stays;
//! - a PC-relative reference (`R_X86_64_PC32`, `R_X86_64_PLT32`,
//!   `R_X86_64_PC64`) to something inside the image stays, and one to an
//!   absolute symbol loses the slide.
//!
//! Relocations that patch sections which are not loaded (debug information)
//! are ignored. Any other relocation type is an error, and the image is left
//! untouched: every relocation is checked before the first one is applied.
//!
//! The image is the ELF file as loaded into memory, with each section at its
//! file offset (the layout the Redox bootloader uses for the kernel).
//!
//! Formats: the ELF-64 Object File Format (version 1.5) and the System V
//! AMD64 psABI (relocation types and their calculations).
//!
//! # Examples
//!
//! ```
//! // Not an ELF file: nothing to relocate.
//! let mut image = [0_u8; 64];
//! assert!(ferric_elfreloc::relocate(&mut image, 0x20_0000).is_err());
//! ```

#![no_std]
#![deny(missing_docs)]
#![forbid(unsafe_code)]

use core::fmt;
use core::mem::{offset_of, size_of};

mod wire;

use wire::{read_le, record, write_le};

const EHDR_SIZE: usize = 64;
const SHDR_SIZE: usize = 64;
const SYM_SIZE: usize = 24;
const RELA_SIZE: usize = 24;

const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EM_X86_64: u16 = 62;

const SHT_SYMTAB: u32 = 2;
const SHT_RELA: u32 = 4;
const SHF_ALLOC: u64 = 2;

const SHN_UNDEF: u16 = 0;
const SHN_LORESERVE: u16 = 0xff00;

const R_X86_64_NONE: u32 = 0;
const R_X86_64_64: u32 = 1;
const R_X86_64_PC32: u32 = 2;
const R_X86_64_PLT32: u32 = 4;
const R_X86_64_32: u32 = 10;
const R_X86_64_32S: u32 = 11;
const R_X86_64_PC64: u32 = 24;

record!(
    /// The little-endian 64-byte ELF-64 file header.
    FileHeader,
    FileHeaderWire,
    EHDR_SIZE,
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
    /// The little-endian 64-byte ELF-64 section header.
    SectionHeader,
    SectionHeaderWire,
    SHDR_SIZE,
    {
        sh_name: u32,
        sh_type: u32,
        sh_flags: u64,
        sh_addr: u64,
        sh_offset: u64,
        sh_size: u64,
        sh_link: u32,
        sh_info: u32,
        sh_addralign: u64,
        sh_entsize: u64,
    }
);

record!(
    /// The little-endian 24-byte ELF-64 symbol table entry.
    Symbol,
    SymbolWire,
    SYM_SIZE,
    {
        st_name: u32,
        st_info: u8,
        st_other: u8,
        st_shndx: u16,
        st_value: u64,
        st_size: u64,
    }
);

record!(
    /// The little-endian 24-byte ELF-64 relocation-with-addend entry.
    ///
    /// `simple_endian` 0.4's `no_std` slice codec covers unsigned integer widths, so the
    /// signed addend is carried as its two's-complement `u64` bit pattern.
    Rela,
    RelaWire,
    RELA_SIZE,
    {
        r_offset: u64,
        r_info: u64,
        r_addend: u64,
    }
);

const _: () = {
    assert!(size_of::<FileHeaderWire>() == EHDR_SIZE);
    assert!(offset_of!(FileHeaderWire, e_ident) == 0);
    assert!(offset_of!(FileHeaderWire, e_machine) == 18);
    assert!(offset_of!(FileHeaderWire, e_entry) == 24);
    assert!(offset_of!(FileHeaderWire, e_shoff) == 40);
    assert!(offset_of!(FileHeaderWire, e_shentsize) == 58);
    assert!(offset_of!(FileHeaderWire, e_shnum) == 60);
    assert!(size_of::<SectionHeaderWire>() == SHDR_SIZE);
    assert!(offset_of!(SectionHeaderWire, sh_name) == 0);
    assert!(offset_of!(SectionHeaderWire, sh_type) == 4);
    assert!(offset_of!(SectionHeaderWire, sh_flags) == 8);
    assert!(offset_of!(SectionHeaderWire, sh_addr) == 16);
    assert!(offset_of!(SectionHeaderWire, sh_offset) == 24);
    assert!(offset_of!(SectionHeaderWire, sh_size) == 32);
    assert!(offset_of!(SectionHeaderWire, sh_link) == 40);
    assert!(offset_of!(SectionHeaderWire, sh_info) == 44);
    assert!(offset_of!(SectionHeaderWire, sh_addralign) == 48);
    assert!(offset_of!(SectionHeaderWire, sh_entsize) == 56);
    assert!(size_of::<SymbolWire>() == SYM_SIZE);
    assert!(offset_of!(SymbolWire, st_name) == 0);
    assert!(offset_of!(SymbolWire, st_info) == 4);
    assert!(offset_of!(SymbolWire, st_other) == 5);
    assert!(offset_of!(SymbolWire, st_shndx) == 6);
    assert!(offset_of!(SymbolWire, st_value) == 8);
    assert!(offset_of!(SymbolWire, st_size) == 16);
    assert!(size_of::<RelaWire>() == RELA_SIZE);
    assert!(offset_of!(RelaWire, r_offset) == 0);
    assert!(offset_of!(RelaWire, r_info) == 8);
    assert!(offset_of!(RelaWire, r_addend) == 16);
};

/// Why an image could not be relocated. The image is unchanged in every case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Not a little-endian ELF-64 file.
    NotElf64,
    /// An ELF file for a machine other than x86_64.
    WrongMachine(u16),
    /// A header, section or table runs past the end of the image.
    Truncated,
    /// A section header names a section index that does not exist.
    BadSectionIndex(u32),
    /// A relocation names a symbol past the end of its symbol table.
    BadSymbol(u32),
    /// The image has no relocations for its loaded sections, so it was not
    /// linked with `--emit-relocs` and cannot move.
    NoRelocations,
    /// A relocation of a type this crate does not handle, at this address.
    UnsupportedType {
        /// The relocation type (`R_X86_64_*`).
        kind: u32,
        /// The address it patches.
        offset: u64,
    },
    /// A relocation patches bytes outside its section.
    OutOfSection {
        /// The address it patches.
        offset: u64,
    },
    /// The relocated value no longer fits its field (a 32-bit reference
    /// moved out of range).
    Overflow {
        /// The address it patches.
        offset: u64,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotElf64 => write!(f, "not a little-endian ELF-64 image"),
            Self::WrongMachine(m) => write!(f, "ELF machine {m} is not x86_64"),
            Self::Truncated => write!(f, "image is truncated"),
            Self::BadSectionIndex(i) => write!(f, "section index {i} does not exist"),
            Self::BadSymbol(i) => write!(f, "symbol index {i} does not exist"),
            Self::NoRelocations => write!(f, "image has no relocations (link with --emit-relocs)"),
            Self::UnsupportedType { kind, offset } => {
                write!(f, "unsupported relocation type {kind} at {offset:#x}")
            }
            Self::OutOfSection { offset } => {
                write!(f, "relocation at {offset:#x} is outside its section")
            }
            Self::Overflow { offset } => {
                write!(f, "relocated value at {offset:#x} does not fit its field")
            }
        }
    }
}

impl core::error::Error for Error {}

/// What [`relocate`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Relocations read for loaded sections.
    pub relocations: usize,
    /// Fields that changed.
    pub patched: usize,
}

/// Moves `image` by `slide` bytes: after this, the image is correct when
/// loaded `slide` bytes above its link address. The entry point moves by the
/// same amount (see [`entry`]).
///
/// A slide of 0 checks the relocations without changing anything.
///
/// # Errors
///
/// Returns an [`Error`] and leaves the image unchanged if it is not an x86_64
/// ELF-64 file, has no relocations for its loaded sections, or has a
/// relocation this crate cannot replay for this slide.
pub fn relocate(image: &mut [u8], slide: u64) -> Result<Stats, Error> {
    let stats = walk(image, slide, false)?;
    if stats.relocations == 0 {
        return Err(Error::NoRelocations);
    }
    walk(image, slide, true)?;
    Ok(stats)
}

/// The image's entry point at its link address.
///
/// # Errors
///
/// Fails if the image is not an x86_64 ELF-64 file.
pub fn entry(image: &[u8]) -> Result<u64, Error> {
    Ok(header(image)?.e_entry)
}

impl SectionHeader {
    fn loaded(&self) -> bool {
        self.sh_flags & SHF_ALLOC != 0
    }
}

/// Where a relocation's target lives, which decides how it moves.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    /// In a loaded section: moves with the image.
    Image,
    /// An absolute or undefined symbol: stays put.
    Fixed,
}

/// Reads and validates the ELF-64 file header.
fn header(image: &[u8]) -> Result<FileHeader, Error> {
    if image.len() < EHDR_SIZE {
        return Err(Error::NotElf64);
    }
    let header = FileHeader::read(image).ok_or(Error::Truncated)?;
    if header.e_ident[..4] != *b"\x7fELF" {
        return Err(Error::NotElf64);
    }
    if header.e_ident[4] != ELFCLASS64 || header.e_ident[5] != ELFDATA2LSB {
        return Err(Error::NotElf64);
    }
    if header.e_machine != EM_X86_64 {
        return Err(Error::WrongMachine(header.e_machine));
    }
    if header.e_shentsize as usize != SHDR_SIZE {
        return Err(Error::NotElf64);
    }
    Ok(header)
}

fn section(image: &[u8], shoff: u64, shnum: u16, index: u32) -> Result<SectionHeader, Error> {
    if index >= u32::from(shnum) {
        return Err(Error::BadSectionIndex(index));
    }
    let at = to_usize(shoff)?
        .checked_add(index as usize * SHDR_SIZE)
        .ok_or(Error::Truncated)?;
    let bytes = image.get(at..).ok_or(Error::Truncated)?;
    SectionHeader::read(bytes).ok_or(Error::Truncated)
}

/// Goes through every relocation of every loaded section. Without `apply`
/// it only checks them; with it, it writes the new values.
fn walk(image: &mut [u8], slide: u64, apply: bool) -> Result<Stats, Error> {
    let header = header(image)?;
    let (shoff, shnum) = (header.e_shoff, header.e_shnum);
    let mut stats = Stats::default();
    for index in 0..u32::from(shnum) {
        let rela = section(image, shoff, shnum, index)?;
        if rela.sh_type != SHT_RELA {
            continue;
        }
        let place = section(image, shoff, shnum, rela.sh_info)?;
        if !place.loaded() {
            continue;
        }
        let symtab = section(image, shoff, shnum, rela.sh_link)?;
        if symtab.sh_type != SHT_SYMTAB || symtab.sh_entsize as usize != SYM_SIZE {
            return Err(Error::BadSectionIndex(rela.sh_link));
        }
        if rela.sh_entsize as usize != RELA_SIZE {
            return Err(Error::Truncated);
        }
        let start = to_usize(rela.sh_offset)?;
        let count = to_usize(rela.sh_size)? / RELA_SIZE;
        for i in 0..count {
            let at = start + i * RELA_SIZE;
            let relocation =
                Rela::read(image.get(at..).ok_or(Error::Truncated)?).ok_or(Error::Truncated)?;
            let (sym, kind) = ((relocation.r_info >> 32) as u32, relocation.r_info as u32);
            stats.relocations += 1;
            let target = symbol_target(image, shoff, shnum, &symtab, sym)?;
            if patch(
                image,
                &place,
                relocation.r_offset,
                kind,
                target,
                slide,
                apply,
            )? {
                stats.patched += 1;
            }
        }
    }
    Ok(stats)
}

fn symbol_target(
    image: &[u8],
    shoff: u64,
    shnum: u16,
    symtab: &SectionHeader,
    sym: u32,
) -> Result<Target, Error> {
    // Symbol 0 is "no symbol": the addend alone is the (absolute) value.
    if sym == 0 {
        return Ok(Target::Fixed);
    }
    if u64::from(sym) >= symtab.sh_size / SYM_SIZE as u64 {
        return Err(Error::BadSymbol(sym));
    }
    let at = to_usize(symtab.sh_offset)? + sym as usize * SYM_SIZE;
    let symbol = Symbol::read(image.get(at..).ok_or(Error::Truncated)?).ok_or(Error::Truncated)?;
    let shndx = symbol.st_shndx;
    if shndx == SHN_UNDEF || shndx >= SHN_LORESERVE {
        // Undefined (a weak symbol resolved to 0) or absolute (SHN_ABS), or
        // another reserved index; none of them move with the image.
        return Ok(Target::Fixed);
    }
    let target = section(image, shoff, shnum, u32::from(shndx))?;
    Ok(if target.loaded() {
        Target::Image
    } else {
        Target::Fixed
    })
}

/// Checks one relocation and, with `apply`, writes its new value. Returns
/// whether the field changes.
fn patch(
    image: &mut [u8],
    place: &SectionHeader,
    offset: u64,
    kind: u32,
    target: Target,
    slide: u64,
    apply: bool,
) -> Result<bool, Error> {
    // How the field's value changes: absolute references to the image gain
    // the slide; PC-relative references to fixed targets lose it, since the
    // place moved and the target did not.
    let delta = match (kind, target) {
        (R_X86_64_NONE, _) => return Ok(false),
        (R_X86_64_64 | R_X86_64_32S | R_X86_64_32, Target::Image) => slide as i128,
        (R_X86_64_PC32 | R_X86_64_PLT32 | R_X86_64_PC64, Target::Fixed) => -(slide as i128),
        (R_X86_64_64 | R_X86_64_32S | R_X86_64_32, Target::Fixed)
        | (R_X86_64_PC32 | R_X86_64_PLT32 | R_X86_64_PC64, Target::Image) => 0,
        _ => return Err(Error::UnsupportedType { kind, offset }),
    };
    let width = match kind {
        R_X86_64_64 | R_X86_64_PC64 => 8,
        _ => 4,
    };
    let rel = offset
        .checked_sub(place.sh_addr)
        .filter(|rel| {
            rel.checked_add(width)
                .is_some_and(|end| end <= place.sh_size)
        })
        .ok_or(Error::OutOfSection { offset })?;
    let at = to_usize(place.sh_offset)?
        .checked_add(to_usize(rel)?)
        .ok_or(Error::Truncated)?;
    if delta == 0 {
        // Still check the field is inside the image.
        read_field(image, at, width)?;
        return Ok(false);
    }
    let old = read_field(image, at, width)?;
    let old = match kind {
        R_X86_64_32 => i128::from(old as u32),
        R_X86_64_64 | R_X86_64_PC64 => i128::from(old as i64),
        _ => i128::from(old as u32 as i32),
    };
    let new = old + delta;
    let fits = match kind {
        R_X86_64_64 | R_X86_64_PC64 => i64::try_from(new).is_ok() || u64::try_from(new).is_ok(),
        R_X86_64_32 => u32::try_from(new).is_ok(),
        _ => i32::try_from(new).is_ok(),
    };
    if !fits {
        return Err(Error::Overflow { offset });
    }
    if apply {
        let out = image.get_mut(at..).ok_or(Error::Truncated)?;
        let wrote = if width == 8 {
            write_le(new as u64, out)
        } else {
            write_le(new as u32, out)
        };
        if !wrote {
            return Err(Error::Truncated);
        }
    }
    Ok(true)
}

fn to_usize(v: u64) -> Result<usize, Error> {
    usize::try_from(v).map_err(|_| Error::Truncated)
}

fn read_field(image: &[u8], at: usize, width: u64) -> Result<u64, Error> {
    let bytes = image.get(at..).ok_or(Error::Truncated)?;
    match width {
        8 => read_le::<u64>(bytes).ok_or(Error::Truncated),
        _ => read_le::<u32>(bytes).map(u64::from).ok_or(Error::Truncated),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    const BASE: u64 = 0xffff_ffff_8000_0000;
    const TEXT: u64 = BASE + 0x1000;
    const ABS: u64 = 0x1234_5678;

    /// One relocation in the test image's `.text`: (offset in .text, type,
    /// symbol index, the value the linker wrote).
    type Rel = (u64, u32, u32, u64);

    /// Builds a minimal linked image: `.text` (16 words of 8 bytes) at
    /// `TEXT`, a non-loaded `.debug` section, symbols for `.text` (section
    /// symbol, index 1) and an absolute symbol (index 2), and the given
    /// relocations against `.text`, plus one against `.debug`.
    fn image(rels: &[Rel]) -> Vec<u8> {
        let text_off = 0x1000_usize;
        let text_len = 128_usize;
        let debug_off = text_off + text_len;
        let debug_len = 8;
        let sym_off = debug_off + debug_len;
        let syms = 3;
        let rela_off = sym_off + syms * SYM_SIZE;
        let rela_debug_off = rela_off + rels.len() * RELA_SIZE;
        let sh_off = rela_debug_off + RELA_SIZE;
        // null, .text, .debug, .symtab, .rela.text, .rela.debug
        let shnum = 6;
        let mut out = std::vec![0_u8; sh_off + shnum * SHDR_SIZE];

        let header = FileHeader {
            e_ident: [
                0x7f,
                b'E',
                b'L',
                b'F',
                ELFCLASS64,
                ELFDATA2LSB,
                1,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
            ],
            e_type: 2,
            e_machine: EM_X86_64,
            e_version: 1,
            e_entry: TEXT,
            e_phoff: 0,
            e_shoff: sh_off as u64,
            e_flags: 0,
            e_ehsize: EHDR_SIZE as u16,
            e_phentsize: 0,
            e_phnum: 0,
            e_shentsize: SHDR_SIZE as u16,
            e_shnum: shnum as u16,
            e_shstrndx: 0,
        };
        out[..EHDR_SIZE].copy_from_slice(&header.bytes());

        let mut put_section = |i: usize, section: SectionHeader| {
            let at = sh_off + i * SHDR_SIZE;
            out[at..at + SHDR_SIZE].copy_from_slice(&section.bytes());
        };
        put_section(
            1,
            SectionHeader {
                sh_name: 0,
                sh_type: 1,
                sh_flags: SHF_ALLOC | 4,
                sh_addr: TEXT,
                sh_offset: text_off as u64,
                sh_size: text_len as u64,
                sh_link: 0,
                sh_info: 0,
                sh_addralign: 8,
                sh_entsize: 0,
            },
        );
        put_section(
            2,
            SectionHeader {
                sh_name: 0,
                sh_type: 1,
                sh_flags: 0,
                sh_addr: 0,
                sh_offset: debug_off as u64,
                sh_size: debug_len as u64,
                sh_link: 0,
                sh_info: 0,
                sh_addralign: 1,
                sh_entsize: 0,
            },
        );
        put_section(
            3,
            SectionHeader {
                sh_name: 0,
                sh_type: SHT_SYMTAB,
                sh_flags: 0,
                sh_addr: 0,
                sh_offset: sym_off as u64,
                sh_size: (syms * SYM_SIZE) as u64,
                sh_link: 0,
                sh_info: 0,
                sh_addralign: 8,
                sh_entsize: SYM_SIZE as u64,
            },
        );
        put_section(
            4,
            SectionHeader {
                sh_name: 0,
                sh_type: SHT_RELA,
                sh_flags: 0,
                sh_addr: 0,
                sh_offset: rela_off as u64,
                sh_size: (rels.len() * RELA_SIZE) as u64,
                sh_link: 3,
                sh_info: 1,
                sh_addralign: 8,
                sh_entsize: RELA_SIZE as u64,
            },
        );
        put_section(
            5,
            SectionHeader {
                sh_name: 0,
                sh_type: SHT_RELA,
                sh_flags: 0,
                sh_addr: 0,
                sh_offset: rela_debug_off as u64,
                sh_size: RELA_SIZE as u64,
                sh_link: 3,
                sh_info: 2,
                sh_addralign: 8,
                sh_entsize: RELA_SIZE as u64,
            },
        );

        // Symbol 1: section symbol of .text. Symbol 2: absolute.
        let s1 = sym_off + SYM_SIZE;
        let symbol1 = Symbol {
            st_name: 0,
            st_info: 3,
            st_other: 0,
            st_shndx: 1,
            st_value: 0,
            st_size: 0,
        };
        out[s1..s1 + SYM_SIZE].copy_from_slice(&symbol1.bytes());
        let s2 = sym_off + 2 * SYM_SIZE;
        let symbol2 = Symbol {
            st_name: 0,
            st_info: 3,
            st_other: 0,
            st_shndx: 0xfff1,
            st_value: ABS,
            st_size: 0,
        };
        out[s2..s2 + SYM_SIZE].copy_from_slice(&symbol2.bytes());

        for (i, &(off, kind, sym, value)) in rels.iter().enumerate() {
            let at = rela_off + i * RELA_SIZE;
            let relocation = Rela {
                r_offset: TEXT + off,
                r_info: (u64::from(sym) << 32) | u64::from(kind),
                r_addend: 0,
            };
            out[at..at + RELA_SIZE].copy_from_slice(&relocation.bytes());
            let field = text_off + off as usize;
            let width = if matches!(kind, R_X86_64_64 | R_X86_64_PC64) {
                8
            } else {
                4
            };
            let wrote = if width == 8 {
                write_le(value, &mut out[field..])
            } else {
                write_le(value as u32, &mut out[field..])
            };
            assert!(wrote);
        }
        // A debug relocation that must be ignored.
        let relocation = Rela {
            r_offset: 0,
            r_info: (1_u64 << 32) | u64::from(R_X86_64_64),
            r_addend: 0,
        };
        out[rela_debug_off..rela_debug_off + RELA_SIZE].copy_from_slice(&relocation.bytes());
        assert!(write_le(0x55_u64, &mut out[debug_off..]));
        out
    }

    fn word(image: &[u8], off: u64, width: usize) -> u64 {
        let at = 0x1000 + off as usize;
        if width == 8 {
            read_le::<u64>(&image[at..]).unwrap()
        } else {
            u64::from(read_le::<u32>(&image[at..]).unwrap())
        }
    }

    #[test]
    fn absolute_references_into_the_image_move() {
        let mut img = image(&[
            (0, R_X86_64_64, 1, TEXT + 0x40),
            (8, R_X86_64_32S, 1, (TEXT + 0x10) & 0xffff_ffff),
        ]);
        let stats = relocate(&mut img, 0x20_0000).unwrap();
        assert_eq!(
            stats,
            Stats {
                relocations: 2,
                patched: 2
            }
        );
        assert_eq!(word(&img, 0, 8), TEXT + 0x40 + 0x20_0000);
        assert_eq!(
            word(&img, 8, 4) as u32 as i32 as i64 as u64,
            TEXT + 0x10 + 0x20_0000
        );
    }

    #[test]
    fn absolute_symbols_stay_and_pc_relative_ones_compensate() {
        let mut img = image(&[
            (0, R_X86_64_64, 2, ABS),
            (8, R_X86_64_PC32, 2, 0x100),
            (16, R_X86_64_PLT32, 1, 0x20),
        ]);
        let stats = relocate(&mut img, 0x3000).unwrap();
        assert_eq!(
            stats,
            Stats {
                relocations: 3,
                patched: 1
            }
        );
        assert_eq!(word(&img, 0, 8), ABS);
        assert_eq!(word(&img, 8, 4) as u32, 0x100_u32.wrapping_sub(0x3000));
        assert_eq!(word(&img, 16, 4), 0x20);
    }

    #[test]
    fn debug_sections_are_ignored() {
        let mut img = image(&[(0, R_X86_64_NONE, 0, 0)]);
        relocate(&mut img, 0x1000).unwrap();
        assert_eq!(&img[0x1080..0x1088], &[0x55, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn unsupported_types_leave_the_image_unchanged() {
        const R_X86_64_GOTPCREL: u32 = 9;
        let mut img = image(&[(0, R_X86_64_64, 1, TEXT), (8, R_X86_64_GOTPCREL, 1, 0)]);
        let before = img.clone();
        assert_eq!(
            relocate(&mut img, 0x1000),
            Err(Error::UnsupportedType {
                kind: R_X86_64_GOTPCREL,
                offset: TEXT + 8
            })
        );
        assert_eq!(img, before);
    }

    #[test]
    fn overflowing_32_bit_references_are_refused() {
        // 0x7fff_f000 as a sign-extended 32-bit field cannot move up 1 MiB.
        let mut img = image(&[(0, R_X86_64_32S, 1, 0x7fff_f000)]);
        assert_eq!(
            relocate(&mut img, 0x10_0000),
            Err(Error::Overflow { offset: TEXT })
        );
    }

    #[test]
    fn relocations_outside_their_section_are_refused() {
        let mut img = image(&[(126, R_X86_64_32S, 1, 0)]);
        assert_eq!(
            relocate(&mut img, 0x1000),
            Err(Error::OutOfSection { offset: TEXT + 126 })
        );
    }

    #[test]
    fn images_without_relocations_are_refused() {
        let mut img = image(&[]);
        assert_eq!(relocate(&mut img, 0x1000), Err(Error::NoRelocations));
        assert_eq!(entry(&img), Ok(TEXT));
    }

    #[test]
    fn non_elf_input_is_refused() {
        let mut junk = [0_u8; 100];
        assert_eq!(relocate(&mut junk, 0), Err(Error::NotElf64));
        let mut short = *b"\x7fELF";
        assert_eq!(relocate(&mut short, 0), Err(Error::NotElf64));
    }
}
