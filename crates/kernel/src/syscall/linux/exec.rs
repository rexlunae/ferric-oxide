//! Tier 1 Linux ABI `execve(2)` ELF64 loader (`x86_64` and `aarch64`), gated by
//! `kernel.linux_abi`.
//!
//! Loads both static (`ET_EXEC` / PIE `ET_DYN`) and dynamic (`PT_INTERP`)
//! Linux ELF64 executables directly inside the kernel with atomic address-space
//! replacement: any error before the point of no return restores the caller's
//! original address space untouched.

use alloc::{string::String, sync::Arc, vec, vec::Vec};

use arrayvec::ArrayString;
use ferric_linux_abi::{
    arch::Arch,
    elf::{
        build_initial_stack, parse_elf64_header, parse_elf64_phdr, AuxvEntry, AuxvType,
        Elf64HeaderInfo, Elf64PhdrInfo, InitialStackSpec, ET_DYN, ET_EXEC, PF_R, PF_W, PF_X,
        PT_INTERP, PT_LOAD, PT_PHDR,
    },
    errno::LinuxErrno,
    proc::StackT,
    types::{AT_EMPTY_PATH, AT_FDCWD, AT_SYMLINK_NOFOLLOW},
};
use syscall::{
    data::Map,
    flag::{
        CallFlags, MapFlags, MODE_FILE, MODE_TYPE, O_NOFOLLOW as REDOX_O_NOFOLLOW,
        O_RDONLY as REDOX_O_RDONLY,
    },
};

use crate::{
    arch::interrupt::InterruptStack,
    context::{self, file::LockedFileDescription, memory::AddrSpaceWrapper, LinuxSignalTable},
    memory::PAGE_SIZE,
    scheme::memory::{MemoryScheme, MemoryType},
    sync::{CleanLockToken, RwLock},
    syscall::{
        fs::{description_op, file_description, release_description},
        mprotect,
        usercopy::UserSlice,
    },
};

use super::{
    align_up_page,
    fs::{open_linux_description, read_user_cstr},
    map_err,
    proc::{call_procmgr, wake_vfork_parent_if_set, PROC_CALL_DISABLE_SETPGID},
    LinuxResult,
};

const MAX_ARGV_COUNT: usize = 512;
const MAX_ENVP_COUNT: usize = 512;
const MAX_ARG_TOTAL_BYTES: usize = 256 * 1024;
const MAX_PHDRS: usize = 128;
const MAX_INTERP_LEN: usize = 512;

/// Default load base for PIE (`ET_DYN`) main executables.
const PIE_MAIN_BASE: usize = 0x0000_5555_5555_0000;
/// Default load base for `PT_INTERP` dynamic linkers (`ld-linux*`/`ld-musl*`).
const INTERP_LOAD_BASE: usize = 0x0000_7f00_0000_0000;
/// User stack top and size (2 MiB) for freshly `execve`'d Linux processes.
const USER_STACK_TOP: usize = 0x0000_7fff_f000_0000;
const USER_STACK_SIZE: usize = 2 * 1024 * 1024;
/// 64 MiB default room reserved above `brk_base`.
const BRK_DEFAULT_GAP: usize = 0x0001_0000;

const PROC_CALL_RENAME: u64 = 13;

/// Copies a NULL-terminated array of C strings (`argv` or `envp`) from user
/// memory with bounded entry and total byte counts.
fn read_user_cstr_array(
    array_ptr: usize,
    max_entries: usize,
    remaining_bytes: &mut usize,
) -> LinuxResult<Vec<String>> {
    if array_ptr == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let ptr_size = core::mem::size_of::<usize>();
    for idx in 0..max_entries {
        let entry_addr = array_ptr
            .checked_add(idx.checked_mul(ptr_size).ok_or(LinuxErrno::E2BIG)?)
            .ok_or(LinuxErrno::EFAULT)?;
        let mut raw_ptr = [0u8; core::mem::size_of::<usize>()];
        UserSlice::ro(entry_addr, ptr_size)
            .map_err(map_err)?
            .copy_to_slice(&mut raw_ptr)
            .map_err(map_err)?;
        let str_ptr = usize::from_ne_bytes(raw_ptr);
        if str_ptr == 0 {
            return Ok(out);
        }
        let s = read_user_cstr(str_ptr)?;
        let cost = s.len().saturating_add(1);
        *remaining_bytes = remaining_bytes.checked_sub(cost).ok_or(LinuxErrno::E2BIG)?;
        out.push(s);
    }
    Err(LinuxErrno::E2BIG)
}

/// Reads exact bytes from an open file description at `offset` into `dst`,
/// returning `ENOEXEC` on unexpected EOF.
fn read_exact_at(
    desc: &Arc<LockedFileDescription>,
    offset: u64,
    dst: &mut [u8],
    token: &mut CleanLockToken,
) -> LinuxResult<()> {
    let (scheme, number, flags) = {
        let d = desc.read(token.token());
        let s = d.scheme_ref.upgrade().map_err(map_err)?;
        (s, d.number, d.flags)
    };
    let mut done = 0usize;
    while done < dst.len() {
        let off = offset.checked_add(done as u64).ok_or(LinuxErrno::ENOEXEC)?;
        let chunk = dst.get_mut(done..).ok_or(LinuxErrno::ENOEXEC)?;
        let n = scheme
            .read_kernel(number, chunk, off, flags, token)
            .map_err(map_err)?;
        if n == 0 {
            return Err(LinuxErrno::ENOEXEC);
        }
        done = done.saturating_add(n);
    }
    Ok(())
}

/// Opens a regular executable ELF file and validates `st_mode` and caller
/// execute permissions (`X_OK` for `(euid, egid)`).
fn validate_executable_desc(
    desc: Arc<LockedFileDescription>,
    token: &mut CleanLockToken,
) -> LinuxResult<Arc<LockedFileDescription>> {
    let (euid, egid) = {
        let ctx = context::current();
        let g = ctx.read(token.token());
        (g.euid, g.egid)
    };
    let stat_res = description_op(
        Arc::clone(&desc),
        token,
        |scheme, _locked, desc_copy, tok| scheme.fstat_kernel(desc_copy.number, tok),
    );
    let st = match stat_res {
        Ok(kstat) => kstat.stat,
        Err(err) => {
            release_description(desc, token);
            return Err(map_err(err));
        }
    };
    if (st.st_mode & MODE_TYPE) != MODE_FILE {
        release_description(desc, token);
        return Err(LinuxErrno::EACCES);
    }
    let exec_ok = if euid == 0 {
        (st.st_mode & 0o111) != 0
    } else if euid == st.st_uid {
        (st.st_mode & 0o100) != 0
    } else if egid == st.st_gid {
        (st.st_mode & 0o010) != 0
    } else {
        (st.st_mode & 0o001) != 0
    };
    if !exec_ok {
        release_description(desc, token);
        return Err(LinuxErrno::EACCES);
    }
    Ok(desc)
}

fn open_executable_file(
    path: &str,
    token: &mut CleanLockToken,
) -> LinuxResult<Arc<LockedFileDescription>> {
    let desc = open_linux_description(AT_FDCWD, path, REDOX_O_RDONLY, 0, token)?;
    validate_executable_desc(desc, token)
}

/// Parsed ELF64 image headers and program headers validated for the active CPU
/// architecture.
struct ParsedElf {
    hdr: Elf64HeaderInfo,
    phdrs: Vec<Elf64PhdrInfo>,
    interp: Option<String>,
}

fn parse_elf_image(
    desc: &Arc<LockedFileDescription>,
    arch: Arch,
    token: &mut CleanLockToken,
) -> LinuxResult<ParsedElf> {
    let mut hdr_bytes = [0u8; 64];
    read_exact_at(desc, 0, &mut hdr_bytes, token)?;
    let hdr = parse_elf64_header(&hdr_bytes).map_err(|_| LinuxErrno::ENOEXEC)?;
    if hdr.arch != arch || !matches!(hdr.e_type, ET_EXEC | ET_DYN) {
        return Err(LinuxErrno::ENOEXEC);
    }
    let phnum = usize::from(hdr.e_phnum);
    if phnum == 0 || phnum > MAX_PHDRS {
        return Err(LinuxErrno::ENOEXEC);
    }
    let phentsize = usize::from(hdr.e_phentsize);
    let table_len = phnum.checked_mul(phentsize).ok_or(LinuxErrno::ENOEXEC)?;
    let mut ph_raw = vec![0u8; table_len];
    read_exact_at(desc, hdr.e_phoff, &mut ph_raw, token)?;

    let mut phdrs = Vec::with_capacity(phnum);
    let mut interp: Option<String> = None;
    for i in 0..phnum {
        let off = i.checked_mul(phentsize).ok_or(LinuxErrno::ENOEXEC)?;
        let slice = ph_raw.get(off..).ok_or(LinuxErrno::ENOEXEC)?;
        let ph = parse_elf64_phdr(slice).map_err(|_| LinuxErrno::ENOEXEC)?;
        if ph.p_type == PT_LOAD && ph.p_filesz > ph.p_memsz {
            return Err(LinuxErrno::ENOEXEC);
        }
        if ph.p_type == PT_INTERP && interp.is_none() {
            let len = usize::try_from(ph.p_filesz).map_err(|_| LinuxErrno::ENOEXEC)?;
            if len == 0 || len > MAX_INTERP_LEN {
                return Err(LinuxErrno::ENOEXEC);
            }
            let mut interp_bytes = vec![0u8; len];
            read_exact_at(desc, ph.p_offset, &mut interp_bytes, token)?;
            let trimmed = match interp_bytes.iter().position(|&b| b == 0) {
                Some(pos) => interp_bytes.get(..pos).unwrap_or(&[]),
                None => &interp_bytes,
            };
            let s = String::from_utf8(trimmed.to_vec()).map_err(|_| LinuxErrno::ENOEXEC)?;
            if s.is_empty() {
                return Err(LinuxErrno::ENOEXEC);
            }
            interp = Some(s);
        }
        phdrs.push(ph);
    }

    Ok(ParsedElf { hdr, phdrs, interp })
}

struct LoadedElf {
    entry: usize,
    load_bias: usize,
    phdr_va: usize,
    max_vaddr: usize,
}

fn pf_to_map_flags(p_flags: u32) -> MapFlags {
    let mut flags = MapFlags::empty();
    if p_flags & PF_R != 0 {
        flags |= MapFlags::PROT_READ;
    }
    if p_flags & PF_W != 0 {
        flags |= MapFlags::PROT_WRITE;
    }
    if p_flags & PF_X != 0 {
        flags |= MapFlags::PROT_EXEC;
    }
    flags
}

/// Maps every `PT_LOAD` segment of `elf` into `space` (which must currently be
/// attached to the active context so `UserSlice` writes target it), copies the
/// file data, zeroes `.bss`, and applies final `mprotect` permissions.
fn map_elf_segments(
    space: &Arc<AddrSpaceWrapper>,
    desc: &Arc<LockedFileDescription>,
    elf: &ParsedElf,
    pie_base: usize,
    token: &mut CleanLockToken,
) -> LinuxResult<LoadedElf> {
    let load_bias: usize = if elf.hdr.e_type == ET_DYN {
        pie_base
    } else {
        0
    };

    let mut min_vaddr = usize::MAX;
    let mut max_vaddr = 0usize;
    let mut phdr_va: Option<usize> = None;

    // First compute the lowest mapped page to locate `AT_PHDR` when no
    // explicit `PT_PHDR` is present.
    for ph in &elf.phdrs {
        if ph.p_type == PT_PHDR {
            let va = usize::try_from(ph.p_vaddr)
                .ok()
                .and_then(|v| v.checked_add(load_bias))
                .ok_or(LinuxErrno::ENOEXEC)?;
            phdr_va = Some(va);
        }
        if ph.p_type == PT_LOAD && ph.p_memsz > 0 {
            let seg_va = usize::try_from(ph.p_vaddr)
                .ok()
                .and_then(|v| v.checked_add(load_bias))
                .ok_or(LinuxErrno::ENOEXEC)?;
            let seg_end = usize::try_from(ph.p_memsz)
                .ok()
                .and_then(|m| seg_va.checked_add(m))
                .and_then(align_up_page)
                .ok_or(LinuxErrno::ENOEXEC)?;
            if seg_va < min_vaddr {
                min_vaddr = seg_va;
            }
            if seg_end > max_vaddr {
                max_vaddr = seg_end;
            }
            if phdr_va.is_none()
                && elf.hdr.e_phoff >= ph.p_offset
                && elf.hdr.e_phoff < ph.p_offset.saturating_add(ph.p_filesz)
            {
                let delta = usize::try_from(elf.hdr.e_phoff.saturating_sub(ph.p_offset))
                    .map_err(|_| LinuxErrno::ENOEXEC)?;
                phdr_va = seg_va.checked_add(delta);
            }
        }
    }

    if max_vaddr == 0 || max_vaddr >= crate::USER_END_OFFSET {
        return Err(LinuxErrno::ENOEXEC);
    }

    // Track mapped page ranges so adjacent segments sharing a page boundary
    // reuse the existing page instead of colliding on `MAP_FIXED_NOREPLACE`.
    let mut mapped_pages: Vec<(usize, usize, MapFlags)> = Vec::new();
    let mut kbuf = vec![0u8; PAGE_SIZE];

    for ph in &elf.phdrs {
        if ph.p_type != PT_LOAD || ph.p_memsz == 0 {
            continue;
        }
        let seg_va = usize::try_from(ph.p_vaddr)
            .ok()
            .and_then(|v| v.checked_add(load_bias))
            .ok_or(LinuxErrno::ENOEXEC)?;
        let page_start = seg_va & !(PAGE_SIZE - 1);
        let seg_end = usize::try_from(ph.p_memsz)
            .ok()
            .and_then(|m| seg_va.checked_add(m))
            .and_then(align_up_page)
            .ok_or(LinuxErrno::ENOEXEC)?;
        if seg_end >= crate::USER_END_OFFSET {
            return Err(LinuxErrno::ENOEXEC);
        }
        let prot = pf_to_map_flags(ph.p_flags);

        // Map any pages in `[page_start, seg_end)` not yet mapped by an
        // earlier segment as RW for population.
        let mut cursor = page_start;
        while cursor < seg_end {
            let already = mapped_pages
                .iter_mut()
                .find(|(s, e, _)| cursor >= *s && cursor < *e);
            if let Some((_, e, existing_prot)) = already {
                *existing_prot |= prot;
                let step_end = (*e).min(seg_end);
                // Temporarily make writable so overlapping page data can be
                // copied.
                mprotect(
                    cursor,
                    step_end.saturating_sub(cursor),
                    MapFlags::PROT_READ | MapFlags::PROT_WRITE,
                    token,
                )
                .map_err(map_err)?;
                cursor = step_end;
            } else {
                let mut next_end = seg_end;
                for (s, _, _) in &mapped_pages {
                    if *s > cursor && *s < next_end {
                        next_end = *s;
                    }
                }
                let map_len = next_end.saturating_sub(cursor);
                let map = Map {
                    offset: 0,
                    size: map_len,
                    flags: MapFlags::MAP_PRIVATE
                        | MapFlags::MAP_FIXED_NOREPLACE
                        | MapFlags::PROT_READ
                        | MapFlags::PROT_WRITE,
                    address: cursor,
                };
                MemoryScheme::fmap_anonymous(space, &map, false, MemoryType::Writeback, token)
                    .map_err(map_err)?;
                mapped_pages.push((cursor, next_end, prot));
                cursor = next_end;
            }
        }

        // Copy `p_filesz` initialized bytes from the executable into the newly
        // mapped anonymous pages (remaining bytes up to `p_memsz` are already
        // zeroed).
        let filesz = usize::try_from(ph.p_filesz).map_err(|_| LinuxErrno::ENOEXEC)?;
        let mut copied = 0usize;
        while copied < filesz {
            let step = (filesz.saturating_sub(copied)).min(PAGE_SIZE);
            let chunk = kbuf.get_mut(..step).ok_or(LinuxErrno::ENOEXEC)?;
            let file_off = ph
                .p_offset
                .checked_add(copied as u64)
                .ok_or(LinuxErrno::ENOEXEC)?;
            read_exact_at(desc, file_off, chunk, token)?;
            let dst_va = seg_va.checked_add(copied).ok_or(LinuxErrno::ENOEXEC)?;
            UserSlice::wo(dst_va, step)
                .map_err(map_err)?
                .copy_from_slice(chunk)
                .map_err(map_err)?;
            copied = copied.saturating_add(step);
        }
    }

    // Apply final segment permissions (`PROT_READ`, `PROT_EXEC`, `PROT_WRITE`).
    for (start, end, prot) in mapped_pages {
        let len = end.saturating_sub(start);
        if len > 0 && prot != (MapFlags::PROT_READ | MapFlags::PROT_WRITE) {
            mprotect(start, len, prot, token).map_err(map_err)?;
        }
    }

    let entry = usize::try_from(elf.hdr.e_entry)
        .ok()
        .and_then(|e| e.checked_add(load_bias))
        .ok_or(LinuxErrno::ENOEXEC)?;

    Ok(LoadedElf {
        entry,
        load_bias,
        phdr_va: phdr_va.unwrap_or(min_vaddr),
        max_vaddr,
    })
}

/// Generates 16 cryptographic random bytes for `AT_RANDOM` using hardware RNG
/// when available, falling back to `/dev/urandom` (`/scheme/rand`) rather than
/// predictable clock values.
fn fill_at_random(token: &mut CleanLockToken) -> LinuxResult<[u8; 16]> {
    let mut out = [0u8; 16];
    if let (Some(w0), Some(w1)) = (ferric_hwrand::u64(), ferric_hwrand::u64()) {
        if let Some(s) = out.get_mut(0..8) {
            s.copy_from_slice(&w0.to_ne_bytes());
        }
        if let Some(s) = out.get_mut(8..16) {
            s.copy_from_slice(&w1.to_ne_bytes());
        }
        return Ok(out);
    }
    let rand_desc = open_linux_description(AT_FDCWD, "/dev/urandom", REDOX_O_RDONLY, 0, token)?;
    let read_res = read_exact_at(&rand_desc, 0, &mut out, token);
    release_description(rand_desc, token);
    read_res.map_err(|_| LinuxErrno::EIO)?;
    Ok(out)
}

/// Linux `execve(2)` — replaces the current Linux process image with the ELF64
/// binary at `path_ptr`.
pub(super) fn linux_execve(
    arch: Arch,
    path_ptr: usize,
    argv_ptr: usize,
    envp_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let path = read_user_cstr(path_ptr)?;
    let main_desc = open_executable_file(&path, token)?;
    linux_execve_desc(arch, main_desc, path, argv_ptr, envp_ptr, token)
}

/// Linux `execveat(2)` — executes an ELF64 binary relative to `dirfd` (or
/// directly from `dirfd` when `AT_EMPTY_PATH` is set and `pathname` is empty).
pub(super) fn linux_execveat(
    arch: Arch,
    dirfd: i32,
    path_ptr: usize,
    argv_ptr: usize,
    envp_ptr: usize,
    flags: u32,
    token: &mut CleanLockToken,
) -> LinuxResult {
    if flags & !(AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW) != 0 {
        return Err(LinuxErrno::EINVAL);
    }
    let path = read_user_cstr(path_ptr)?;
    let (main_desc, display_path) = if path.is_empty() && (flags & AT_EMPTY_PATH) != 0 {
        let fd = super::lower_fd(dirfd as usize)?;
        let desc = file_description(fd, token).map_err(map_err)?;
        let validated = validate_executable_desc(desc, token)?;
        let resolved = super::fs::linux_path_of_description(&validated, token)
            .unwrap_or_else(|_| alloc::format!("/proc/self/fd/{dirfd}"));
        (validated, resolved)
    } else {
        let mut open_flags = REDOX_O_RDONLY;
        if flags & AT_SYMLINK_NOFOLLOW != 0 {
            open_flags |= REDOX_O_NOFOLLOW;
        }
        let desc = open_linux_description(dirfd, &path, open_flags, 0, token)?;
        let validated = validate_executable_desc(desc, token)?;
        let resolved = if dirfd != AT_FDCWD && !path.starts_with('/') {
            super::fs::linux_path_of_description(&validated, token).unwrap_or(path)
        } else {
            path
        };
        (validated, resolved)
    };
    linux_execve_desc(arch, main_desc, display_path, argv_ptr, envp_ptr, token)
}

fn linux_execve_desc(
    arch: Arch,
    main_desc: Arc<LockedFileDescription>,
    path: String,
    argv_ptr: usize,
    envp_ptr: usize,
    token: &mut CleanLockToken,
) -> LinuxResult {
    let mut remaining = MAX_ARG_TOTAL_BYTES;
    let argv_owned = match read_user_cstr_array(argv_ptr, MAX_ARGV_COUNT, &mut remaining) {
        Ok(v) => v,
        Err(err) => {
            release_description(main_desc, token);
            return Err(err);
        }
    };
    let envp_owned = match read_user_cstr_array(envp_ptr, MAX_ENVP_COUNT, &mut remaining) {
        Ok(v) => v,
        Err(err) => {
            release_description(main_desc, token);
            return Err(err);
        }
    };

    let main_elf = match parse_elf_image(&main_desc, arch, token) {
        Ok(parsed) => parsed,
        Err(err) => {
            release_description(main_desc, token);
            return Err(err);
        }
    };

    // If `PT_INTERP` is present, open and validate the dynamic linker as a
    // regular executable before swapping address spaces.
    let interp_pair = if let Some(ref interp_path) = main_elf.interp {
        let interp_desc = match open_executable_file(interp_path, token) {
            Ok(d) => d,
            Err(err) => {
                release_description(main_desc, token);
                return Err(err);
            }
        };
        match parse_elf_image(&interp_desc, arch, token) {
            Ok(interp_elf) => Some((interp_desc, interp_elf)),
            Err(err) => {
                release_description(interp_desc, token);
                release_description(main_desc, token);
                return Err(err);
            }
        }
    } else {
        None
    };

    let new_space = match AddrSpaceWrapper::new() {
        Ok(s) => s,
        Err(err) => {
            if let Some((d, _)) = interp_pair {
                release_description(d, token);
            }
            release_description(main_desc, token);
            return Err(map_err(err));
        }
    };

    let (euid, egid) = {
        let ctx = context::current();
        let g = ctx.read(token.token());
        (g.euid, g.egid)
    };

    // Switch to `new_space` while keeping `old_space` alive for atomic rollback
    // on any load failure.
    let old_space = {
        let cur = context::current();
        let mut g = cur.write(token.token());
        let (ctx, l4) = g.token_split();
        ctx.set_addr_space(Some(Arc::clone(&new_space)), l4)
    };

    let load_result = (|| -> LinuxResult<(usize, usize, usize)> {
        let main_loaded =
            map_elf_segments(&new_space, &main_desc, &main_elf, PIE_MAIN_BASE, token)?;
        let (start_entry, at_base) = if let Some((ref interp_desc, ref interp_elf)) = interp_pair {
            let interp_loaded =
                map_elf_segments(&new_space, interp_desc, interp_elf, INTERP_LOAD_BASE, token)?;
            (interp_loaded.entry, interp_loaded.load_bias)
        } else {
            (main_loaded.entry, 0)
        };

        // Map 2 MiB user stack at `[USER_STACK_TOP - USER_STACK_SIZE, USER_STACK_TOP)`.
        let stack_base = USER_STACK_TOP.saturating_sub(USER_STACK_SIZE);
        let stack_map = Map {
            offset: 0,
            size: USER_STACK_SIZE,
            flags: MapFlags::MAP_PRIVATE
                | MapFlags::MAP_FIXED_NOREPLACE
                | MapFlags::PROT_READ
                | MapFlags::PROT_WRITE,
            address: stack_base,
        };
        MemoryScheme::fmap_anonymous(&new_space, &stack_map, false, MemoryType::Writeback, token)
            .map_err(map_err)?;

        let argv_refs: Vec<&str> = if argv_owned.is_empty() {
            vec![path.as_str()]
        } else {
            argv_owned.iter().map(String::as_str).collect()
        };
        let envp_refs: Vec<&str> = envp_owned.iter().map(String::as_str).collect();

        let auxv = [
            AuxvEntry::new(AuxvType::Phdr, main_loaded.phdr_va as u64),
            AuxvEntry::new(AuxvType::Phent, u64::from(main_elf.hdr.e_phentsize)),
            AuxvEntry::new(AuxvType::Phnum, u64::from(main_elf.hdr.e_phnum)),
            AuxvEntry::new(AuxvType::Pagesz, PAGE_SIZE as u64),
            AuxvEntry::new(AuxvType::Base, at_base as u64),
            AuxvEntry::new(AuxvType::Flags, 0),
            AuxvEntry::new(AuxvType::Entry, main_loaded.entry as u64),
            AuxvEntry::new(AuxvType::Uid, u64::from(euid)),
            AuxvEntry::new(AuxvType::Euid, u64::from(euid)),
            AuxvEntry::new(AuxvType::Gid, u64::from(egid)),
            AuxvEntry::new(AuxvType::Egid, u64::from(egid)),
            AuxvEntry::new(AuxvType::Clktck, 100),
            AuxvEntry::new(AuxvType::Secure, 0),
        ];

        let spec = InitialStackSpec {
            stack_top: USER_STACK_TOP as u64,
            argv: &argv_refs,
            envp: &envp_refs,
            auxv: &auxv,
            random_bytes: fill_at_random(token)?,
            execfn: Some(path.as_str()),
        };
        let built = build_initial_stack(&spec).map_err(|_| LinuxErrno::E2BIG)?;
        if built.bytes.len() > USER_STACK_SIZE {
            return Err(LinuxErrno::E2BIG);
        }
        UserSlice::wo(built.sp as usize, built.bytes.len())
            .map_err(map_err)?
            .copy_from_slice(&built.bytes)
            .map_err(map_err)?;

        let initial_brk = align_up_page(main_loaded.max_vaddr.saturating_add(BRK_DEFAULT_GAP))
            .unwrap_or(main_loaded.max_vaddr);
        Ok((start_entry, built.sp as usize, initial_brk))
    })();

    if let Some((d, _)) = interp_pair {
        release_description(d, token);
    }
    release_description(main_desc, token);

    let (entry, initial_sp, initial_brk) = match load_result {
        Ok(ok) => ok,
        Err(err) => {
            // Roll back atomically to the caller's original address space.
            let _ = {
                let cur = context::current();
                let mut g = cur.write(token.token());
                let (ctx, l4) = g.token_split();
                ctx.set_addr_space(old_space, l4)
            };
            if let Ok(space) = Arc::try_unwrap(new_space) {
                space.into_drop(token);
            }
            return Err(err);
        }
    };

    // Point of no return: terminate any sibling `CLONE_THREAD` threads in this
    // thread group, wait for them to exit, release old address space, close
    // `FD_CLOEXEC` lower descriptors, reset signal handlers & TLS, notify
    // `procmgr`, wake any waiting `vfork` parent, and enter the new image.
    let cur_pid = context::current().read(token.token()).pid;
    let cur_lock = Arc::clone(&*context::current());
    let mut siblings = Vec::new();
    {
        let mut l1 = token.token();
        let mut contexts_guard = context::contexts(l1.downgrade());
        let (contexts, mut l2) = contexts_guard.token_split();
        for ctx_ref in contexts.iter() {
            let ctx_arc = &ctx_ref.0;
            if Arc::ptr_eq(ctx_arc, &cur_lock) {
                continue;
            }
            let guard = ctx_arc.read(l2.token());
            if guard.abi == ferric_linux_abi::Abi::Linux
                && guard.pid == cur_pid
                && !guard.status.is_dead()
            {
                siblings.push(Arc::clone(ctx_arc));
            }
        }
    }
    for sib in &siblings {
        let cpu = {
            let mut g = sib.write(token.token());
            g.being_sigkilled = true;
            g.unblock_no_ipi();
            g.cpu_id
        };
        context::wakeup_context(sib, cpu, &mut token.downgrade());
    }
    if !siblings.is_empty() {
        for _ in 0..1024 {
            let any_alive = siblings
                .iter()
                .any(|sib| !sib.read(token.token()).status.is_dead());
            if !any_alive {
                break;
            }
            context::switch(context::ScheduleReason::Yield, token);
        }
    }
    drop(siblings);

    if let Some(old) = old_space
        && let Ok(space) = Arc::try_unwrap(old)
    {
        space.into_drop(token);
    }

    {
        let mut l0 = token.token();
        let mut space_guard = new_space.acquire_write(l0.downgrade());
        space_guard.linux_brk_base = initial_brk;
        space_guard.linux_brk_current = initial_brk;
    }

    let cloexec_fds = {
        let cur = context::current();
        let mut g = cur.read(token.token());
        let (ctx, mut subtoken) = g.token_split();
        let mut files = ctx.files.write(subtoken.token());
        files.take_cloexec_lower()
    };
    for fd in cloexec_fds {
        let _ = fd.close(token);
    }

    let basename = path.rsplit('/').next().unwrap_or(&path);
    let mut name_buf = basename.as_bytes().to_vec();
    let _ = call_procmgr(&mut name_buf, CallFlags::WRITE, &[PROC_CALL_RENAME], token);
    let mut empty = [];
    let _ = call_procmgr(
        &mut empty,
        CallFlags::empty(),
        &[PROC_CALL_DISABLE_SETPGID],
        token,
    );

    let mut arr_name = ArrayString::new();
    for ch in basename.chars() {
        if arr_name.try_push(ch).is_err() {
            break;
        }
    }

    {
        let cur = context::current();
        let mut g = cur.write(token.token());
        let (ctx, mut subtoken) = g.token_split();
        ctx.name = arr_name;
        ctx.linux.exec_path = if path.starts_with('/') {
            ferric_linux_abi::fs::normalize_posix_path("/", &path)
        } else {
            ferric_linux_abi::fs::normalize_posix_path(&ctx.linux.cwd_path, &path)
        };
        ctx.linux.tid = cur_pid;
        ctx.linux.initial_brk = initial_brk;
        ctx.linux.clear_child_tid = 0;
        ctx.linux.robust_list_head = 0;
        ctx.linux.robust_list_len = 0;
        ctx.linux.sigaltstack = StackT::default();
        // Reset caught handlers to SIG_DFL while preserving SIG_IGN and
        // detaching from any shared CLONE_SIGHAND table.
        let mut next_table = ctx
            .linux
            .sigactions
            .as_ref()
            .map(|tbl| tbl.read(subtoken.token()).clone())
            .unwrap_or_else(LinuxSignalTable::new);
        next_table.reset_for_exec();
        ctx.linux.sigactions = Some(Arc::new(RwLock::new(next_table)));

        // Reset TLS base to 0 for the new image.
        let env = crate::syscall::EnvRegisters::default();
        let _ = ctx.write_current_env_regs(env);

        if let Some(regs) = ctx.regs_mut() {
            *regs = InterruptStack::default();
            regs.init();
            regs.set_instr_pointer(entry);
            regs.set_stack_pointer(initial_sp);
        }
    }

    wake_vfork_parent_if_set(token);
    Ok(0)
}
