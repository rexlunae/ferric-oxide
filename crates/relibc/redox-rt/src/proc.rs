//! Process handles, address-space setup and fork/exec handoffs.
//!
//! Fork materializes and retains its stack handoff through the address-space
//! snapshot; architecture trampolines consume that snapshot in the child. Exec
//! derives the mmap floor from ELF image spans, leaving other free holes usable
//! even when arguments and environment are placed above the randomized stack.

use core::{cell::SyncUnsafeCell, cmp, fmt::Debug, mem::size_of, ops::Range};

use crate::{
    DYNAMIC_PROC_INFO, RtTcb, StaticProcInfo,
    arch::*,
    auxv_defs::*,
    read_proc_meta,
    sys::{fstat, open, sys_call, sys_call_wo},
};
use redox_protocols::protocol::{O_CLOEXEC, ProcCall, ThreadCall};

use alloc::{boxed::Box, vec};

use goblin::elf::header::ET_DYN;
use simple_endian::{FromSlice, LittleEndian};
//TODO: allow use of either 32-bit or 64-bit programs
#[cfg(target_pointer_width = "32")]
use goblin::elf32::{
    header::Header,
    program_header::program_header32::{PF_R, PF_W, PF_X, PT_INTERP, PT_LOAD, ProgramHeader},
};
#[cfg(target_pointer_width = "64")]
use goblin::elf64::{
    header::Header,
    program_header::program_header64::{
        PF_R, PF_W, PF_X, PT_INTERP, PT_LOAD, PT_NOTE, ProgramHeader,
    },
};

use syscall::{
    CallFlags, GrantDesc, GrantFlags, MAP_FIXED_NOREPLACE, MAP_SHARED, Map, PAGE_SIZE, PROT_EXEC,
    PROT_READ, PROT_WRITE, SetSighandlerData,
    error::*,
    flag::{MapFlags, SEEK_SET},
};

pub enum FexecResult {
    Interp {
        path: Box<[u8]>,
        interp_override: InterpOverride,
    },
}
pub struct InterpOverride {
    phdrs_vaddr: usize,
    at_entry: usize,
    at_phnum: usize,
    at_phent: usize,
    name: Box<[u8]>,
    min_mmap_addr: usize,
    grants_fd: usize,
    abi: ferric_linux_abi::Abi,
    initial_brk: usize,
}

pub struct ExtraInfo<'a> {
    pub cwd: Option<&'a [u8]>,
    // POSIX states that while sigactions are reset, ignored sigactions will remain ignored.
    pub sigignmask: u64,
    // POSIX also states that the sigprocmask must be preserved across execs.
    pub sigprocmask: u64,
    /// File mode creation mask (POSIX)
    pub umask: u32,
    /// Thread handle
    pub thr_fd: usize,
    /// Process handle
    pub proc_fd: usize,
    /// Namespace handle
    pub ns_fd: Option<usize>,
    /// CWD handle
    pub cwd_fd: Option<usize>,
    /// Filetable handle
    pub filetable_fd: Option<usize>,
    /// If the process for which the image is to be loaded the same as the currently running process
    pub same_process: bool,
}

#[expect(clippy::too_many_arguments)]
pub fn fexec_impl(
    image_file: FdGuardUpper,
    thread_fd: &FdGuardUpper,
    proc_fd: &FdGuardUpper,
    path: &[u8],
    args: &[&[u8]],
    envs: &[&[u8]],
    extrainfo: &ExtraInfo,
    interp_override: Option<InterpOverride>,
) -> Result<Option<FexecResult>> {
    // Here, we do the minimum part of loading an application, which is what the kernel used to do.
    // We load the executable into memory (albeit at different offsets in this executable), fix
    // some misalignments, and then switch address space.

    // Take RAII ownership of `interp_override.grants_fd` before any fallible
    // header checks so a malformed interpreter never leaks the address space fd.
    let interp_grants_fd = match interp_override.as_ref() {
        Some(interp) => Some(FdGuard::new(interp.grants_fd).to_upper()?),
        None => None,
    };

    let mut header_bytes = [0_u8; size_of::<Header>()];
    pread_all(&image_file, 0, &mut header_bytes)?;
    let header = Header::from_bytes(&header_bytes);

    if header.e_ident[..4] != [0x7F, 0x45, 0x4C, 0x46] {
        // Not an ELF, according to posix_spawn() just throw error here
        return Err(Error::new(ENOEXEC));
    }

    let grants_fd = if let Some(fd) = interp_grants_fd {
        fd
    } else {
        let current_addrspace_fd = thread_fd.dup_into_upper(b"addrspace")?;
        current_addrspace_fd.dup_into_upper(b"empty")?
    };
    grants_fd.fcntl(syscall::F_SETFD, O_CLOEXEC)?;

    // Never allow more than 1 MiB of program headers.
    const MAX_PH_SIZE: usize = 1024 * 1024;
    let phentsize = u64::from(header.e_phentsize) as usize;
    let phnum = u64::from(header.e_phnum) as usize;
    let pheaders_size = phentsize
        .saturating_mul(phnum)
        .saturating_add(size_of::<Header>());

    if pheaders_size > MAX_PH_SIZE {
        return Err(Error::new(E2BIG));
    }
    let mut phs_raw = vec![0_u8; pheaders_size];
    phs_raw[..size_of::<Header>()].copy_from_slice(&header_bytes);
    let phs = &mut phs_raw[size_of::<Header>()..];

    // TODO: Remove clone, but this would require more as_refs and as_muts
    let mut min_mmap_addr = interp_override
        .as_ref()
        .map(|interp| interp.min_mmap_addr)
        .unwrap_or(PAGE_SIZE);
    let mut update_min_mmap_addr = |addr: usize, size: usize| {
        min_mmap_addr = cmp::max(min_mmap_addr, (addr + size).next_multiple_of(PAGE_SIZE));
    };

    #[cfg(target_pointer_width = "64")]
    let header_e_phoff = header.e_phoff;
    #[cfg(target_pointer_width = "32")]
    let header_e_phoff = u64::from(header.e_phoff);
    pread_all(&image_file, header_e_phoff, phs).map_err(|_| Error::new(EIO))?;

    let mut span: Option<Range<usize>> = None;
    for ph_idx in 0..phnum {
        let ph_bytes = &phs[ph_idx * phentsize..(ph_idx + 1) * phentsize];
        let segment: &ProgramHeader =
            plain::from_bytes(ph_bytes).map_err(|_| Error::new(EINVAL))?;
        if segment.p_type != PT_LOAD {
            continue;
        }

        let voff = segment.p_vaddr as usize % PAGE_SIZE;
        let vaddr = segment.p_vaddr as usize - voff;
        let vsize = (segment.p_memsz as usize + voff).next_multiple_of(segment.p_align as usize);
        let b = vaddr..vaddr + vsize;

        span = Some(if let Some(a) = span {
            a.start.min(b.start)..a.end.max(b.end)
        } else {
            b
        });
    }
    let span = span.expect("ELF executables must contain at least one `PT_LOAD` segment");
    let span_size = (span.end - span.start).next_multiple_of(PAGE_SIZE);

    let base_addr = if header.e_type == ET_DYN {
        // PIE
        let addr = mmap_anon_remote(&grants_fd, 0, 0, span_size, MapFlags::PROT_NONE)?;
        update_min_mmap_addr(addr, span_size);
        addr
    } else {
        mmap_anon_remote(
            &grants_fd,
            0,
            span.start,
            span_size,
            MapFlags::MAP_FIXED_NOREPLACE,
        )?;
        update_min_mmap_addr(span.start, span_size);
        0
    };

    // Ferric Oxide: the program, or on the second pass its interpreter.
    record_image(&grants_fd, base_addr, path);

    let mut phdrs_vaddr = 0;
    let mut interpreter = None;
    #[cfg(target_pointer_width = "64")]
    let mut has_gnu_linux_note = false;
    let main_brk = base_addr
        .saturating_add(span.end)
        .next_multiple_of(PAGE_SIZE);

    for ph_idx in 0..phnum {
        let ph_bytes = &phs[ph_idx * phentsize..(ph_idx + 1) * phentsize];
        let segment: &ProgramHeader =
            plain::from_bytes(ph_bytes).map_err(|_| Error::new(EINVAL))?;
        let mut flags = if segment.p_flags & PF_R == PF_R {
            syscall::PROT_READ
        } else {
            syscall::PROT_NONE
        };

        // W ^ X. If it is executable, do not allow it to be writable, even if requested
        if segment.p_flags & PF_X == PF_X {
            flags |= syscall::PROT_EXEC;
        } else if segment.p_flags & PF_W == PF_W {
            flags |= syscall::PROT_WRITE;
        }

        match segment.p_type {
            // PT_INTERP must come before any PT_LOAD, so we don't have to iterate twice.
            PT_INTERP => {
                let mut interp = vec![0_u8; segment.p_filesz as usize];
                #[cfg(target_pointer_width = "64")]
                let segment_p_offset = segment.p_offset;
                #[cfg(target_pointer_width = "32")]
                let segment_p_offset = u64::from(segment.p_offset);
                pread_all(&image_file, segment_p_offset, &mut interp)?;

                interpreter = Some(interp.into_boxed_slice());
            }
            PT_LOAD => {
                let voff = segment.p_vaddr as usize % PAGE_SIZE;
                let vaddr = segment.p_vaddr as usize - voff;
                let filesz = segment.p_filesz as usize;

                let total_page_count = (segment.p_memsz as usize + voff).div_ceil(PAGE_SIZE);

                // The case where segments overlap so that they share one page, is not handled.
                // TODO: Should it be?

                if segment.p_filesz > segment.p_memsz {
                    return Err(Error::new(ENOEXEC));
                }

                mmap_anon_remote(
                    &grants_fd,
                    0,
                    base_addr + vaddr,
                    total_page_count * PAGE_SIZE,
                    flags | MapFlags::MAP_FIXED,
                )?;

                if segment.p_offset <= header.e_phoff
                    && header.e_phoff < segment.p_offset + segment.p_filesz
                {
                    phdrs_vaddr =
                        (header.e_phoff - segment.p_offset + segment.p_vaddr) as usize + base_addr;
                }

                // TODO: Attempt to mmap with MAP_PRIVATE directly from the image file instead.

                if filesz > 0 {
                    let (_guard, dst_memory) = unsafe {
                        MmapGuard::map_mut_anywhere(
                            &grants_fd,
                            base_addr + vaddr,                           // offset
                            (voff + filesz).next_multiple_of(PAGE_SIZE), // size
                        )?
                    };
                    #[cfg(target_pointer_width = "64")]
                    let segment_p_offset = segment.p_offset;
                    #[cfg(target_pointer_width = "32")]
                    let segment_p_offset = u64::from(segment.p_offset);
                    pread_all(
                        &image_file,
                        segment_p_offset,
                        &mut dst_memory[voff..voff + filesz],
                    )?;
                }
            }
            #[cfg(target_pointer_width = "64")]
            PT_NOTE if interp_override.is_none() && !has_gnu_linux_note => {
                if ferric_linux_abi::elf::scan_note_segment_for_gnu_linux(
                    segment.p_offset,
                    segment.p_filesz,
                    |off, buf| pread_all(&image_file, off, buf),
                ) {
                    has_gnu_linux_note = true;
                }
            }
            _ => continue,
        }
    }

    let (target_abi, initial_brk) = if let Some(ref o) = interp_override {
        (o.abi, o.initial_brk)
    } else {
        #[cfg(target_pointer_width = "64")]
        let abi = {
            let interp_str = interpreter.as_deref().and_then(|raw| {
                let trimmed = raw.split(|&b| b == 0).next().unwrap_or(raw);
                core::str::from_utf8(trimmed).ok()
            });
            ferric_linux_abi::elf::select_elf_abi(header.e_ident[7], interp_str, has_gnu_linux_note)
                .0
        };
        #[cfg(not(target_pointer_width = "64"))]
        let abi = ferric_linux_abi::Abi::Redox;
        (abi, main_brk)
    };

    let is_linux = target_abi == ferric_linux_abi::Abi::Linux;
    // Validate kernel Linux ABI support before handing off to an interpreter or
    // mutating any live process state (signal handlers, process name, setpgid).
    let linux_abi_fd = if is_linux {
        Some(
            thread_fd
                .dup_into_upper(b"abi")
                .map_err(|_| Error::new(ENOEXEC))?,
        )
    } else {
        None
    };

    // Reserve contiguous virtual address headroom above `initial_brk` so
    // loader-created mappings (interpreter, startup strings/auxv) and later
    // anonymous mmaps do not land directly at the program break and block
    // Linux `brk` heap expansion (including static PIEs with ASLR off).
    if is_linux {
        const LINUX_BRK_GAP: usize = 64 * 1024 * 1024;
        let brk_floor = initial_brk.saturating_add(LINUX_BRK_GAP);
        if brk_floor > min_mmap_addr {
            min_mmap_addr = brk_floor;
        }
        let mmap_min_fd = grants_fd.dup_into_upper(b"mmap-min-addr")?;
        let _ = mmap_min_fd.write(&usize::to_ne_bytes(min_mmap_addr));
    }

    if let Some(interpreter_path) = interpreter {
        return Ok(Some(FexecResult::Interp {
            path: interpreter_path,
            interp_override: InterpOverride {
                at_entry: base_addr + header.e_entry as usize,
                at_phnum: phnum,
                at_phent: phentsize,
                phdrs_vaddr,
                name: path.into(),
                min_mmap_addr,
                grants_fd: grants_fd.take(),
                abi: target_abi,
                initial_brk,
            },
        }));
    }

    let stack_top = stack_top();
    mmap_anon_remote(
        &grants_fd,
        0,
        stack_top - STACK_SIZE,
        STACK_SIZE,
        MapFlags::PROT_READ | MapFlags::PROT_WRITE | MapFlags::MAP_FIXED_NOREPLACE,
    )?;
    // Ferric Oxide: reserve an inaccessible guard page below the main thread's stack, so an
    // overflow faults instead of running into whatever is mapped below. Best effort: if the page
    // is already taken, exec goes ahead without the guard.
    let _ = mmap_anon_remote(
        &grants_fd,
        0,
        stack_top - STACK_SIZE - PAGE_SIZE,
        PAGE_SIZE,
        MapFlags::PROT_NONE | MapFlags::MAP_FIXED_NOREPLACE,
    );

    let mut sp = stack_top;
    let mut stack_page = Option::<MmapGuard>::None;

    let mut push = |word: usize| -> Result<()> {
        let old_page_no = sp / PAGE_SIZE;
        sp -= size_of::<usize>();
        let new_page_no = sp / PAGE_SIZE;
        let new_page_off = sp % PAGE_SIZE;

        let page = if let Some(ref mut page) = stack_page
            && old_page_no == new_page_no
        {
            page
        } else if let Some(ref mut stack_page) = stack_page {
            stack_page.remap(new_page_no * PAGE_SIZE, PROT_READ | PROT_WRITE)?;
            stack_page
        } else {
            let new = MmapGuard::map(
                &grants_fd,
                &Map {
                    offset: new_page_no * PAGE_SIZE,
                    size: PAGE_SIZE,
                    flags: PROT_READ | PROT_WRITE,
                    address: 0, // let kernel decide
                },
            )?;

            stack_page.insert(new)
        };

        unsafe {
            page.as_mut_ptr_slice()
                .as_mut_ptr()
                .add(new_page_off)
                .cast::<usize>()
                .write(word);
        }

        Ok(())
    };

    let exec_name = interp_override.as_ref().map_or(path, |o| &o.name);

    // System V AMD64 and AAPCS64 require SP to be 16-byte aligned at `_start`.
    // Every auxv entry pushes 2 words (16 bytes), so pad 1 word when the count
    // of argc + argv + NULL + envp + NULL words is odd.
    if is_linux {
        let non_auxv_words = 1 + args.len() + 1 + envs.len() + 1;
        if non_auxv_words % 2 == 1 {
            push(0)?;
        }
    }

    push(0)?;
    push(AT_NULL)?;
    if let Some(ref r#override) = interp_override {
        push(r#override.at_entry)?;
        push(AT_ENTRY)?;
        push(base_addr)?;
        push(AT_BASE)?;
        push(r#override.phdrs_vaddr)?;
        push(AT_PHDR)?;
    } else {
        push(base_addr + header.e_entry as usize)?;
        push(AT_ENTRY)?;
        push(phdrs_vaddr)?;
        push(AT_PHDR)?;
    }
    push(
        interp_override
            .as_ref()
            .map_or(header.e_phnum as usize, |o| o.at_phnum),
    )?;
    push(AT_PHNUM)?;
    push(
        interp_override
            .as_ref()
            .map_or(header.e_phentsize as usize, |o| o.at_phent),
    )?;
    push(AT_PHENT)?;
    if is_linux {
        use ferric_linux_abi::elf::AuxvType;
        push(PAGE_SIZE)?;
        push(AuxvType::Pagesz as usize)?;
        push(100)?;
        push(AuxvType::Clktck as usize)?;
        push(0)?;
        push(AuxvType::Secure as usize)?;
        let meta = read_proc_meta(proc_fd).unwrap_or_default();
        push(meta.ruid as usize)?;
        push(AuxvType::Uid as usize)?;
        push(meta.euid as usize)?;
        push(AuxvType::Euid as usize)?;
        push(meta.rgid as usize)?;
        push(AuxvType::Gid as usize)?;
        push(meta.egid as usize)?;
        push(AuxvType::Egid as usize)?;
    } else {
        push(stack_top)?;
        push(AT_FERRIC_STACK_TOP)?;
    }

    let linux_extra_bytes = if is_linux {
        16 + 1 + exec_name.len() + 1
    } else {
        0
    };
    let total_args_envs_auxvpointee_size = args.iter().map(|arg| arg.len() + 1).sum::<usize>()
        + envs.iter().map(|env| env.len() + 1).sum::<usize>()
        + extrainfo.cwd.map_or(0, |s| s.len() + 1)
        + linux_extra_bytes;
    let args_envs_size_aligned = total_args_envs_auxvpointee_size.next_multiple_of(PAGE_SIZE);
    let target_args_env_address = mmap_anon_remote(
        &grants_fd,
        0,
        0,
        args_envs_size_aligned,
        MapFlags::PROT_READ | MapFlags::PROT_WRITE,
    )?;
    // Only ELF images establish the mmap floor. Best-fit allocation can put this
    // payload above the randomized stack; raising the floor to it would confine
    // every later heap/library mapping to the small gap below the user-space end.
    // Its grant already prevents later mappings from overwriting the payload.

    let mut offset = 0;

    let mut argc = 0;

    {
        let mut append = |source_slice: &[u8]| -> Result<usize> {
            // TODO
            let address = target_args_env_address + offset;

            if !source_slice.is_empty() {
                let containing_page = address.div_floor(PAGE_SIZE) * PAGE_SIZE;
                let displacement = address - containing_page;
                let size = source_slice.len() + displacement;
                let aligned_size = size.next_multiple_of(PAGE_SIZE);

                let (_guard, memory) = unsafe {
                    MmapGuard::map_mut_anywhere(&grants_fd, containing_page, aligned_size)?
                };
                memory[displacement..][..source_slice.len()].copy_from_slice(source_slice);
            }

            offset += source_slice.len() + 1;
            Ok(address)
        };

        if is_linux {
            use ferric_linux_abi::elf::AuxvType;
            let mut random_bytes = [0u8; 16];
            let raw_fd =
                crate::sys::open_into_upper("/scheme/rand", syscall::O_RDONLY | O_CLOEXEC)?;
            let rand_fd = FdGuard::new(raw_fd);
            let mut filled = 0usize;
            while filled < random_bytes.len() {
                match rand_fd.read(&mut random_bytes[filled..]) {
                    Ok(0) => return Err(Error::new(EIO)),
                    Ok(n) => filled += n,
                    Err(Error { errno: EINTR }) => continue,
                    Err(err) => return Err(err),
                }
            }
            let random_addr = append(&random_bytes)?;
            push(random_addr)?;
            push(AuxvType::Random as usize)?;
            let execfn_addr = append(exec_name)?;
            push(execfn_addr)?;
            push(AuxvType::Execfn as usize)?;
        } else {
            if let Some(cwd) = extrainfo.cwd {
                push(append(cwd)?)?;
                push(AT_REDOX_INITIAL_CWD_PTR)?;
                push(cwd.len())?;
                push(AT_REDOX_INITIAL_CWD_LEN)?;
            }

            #[cfg(target_pointer_width = "32")]
            {
                push((extrainfo.sigignmask >> 32) as usize)?;
                push(AT_REDOX_INHERITED_SIGIGNMASK_HI)?;
            }
            push(extrainfo.sigignmask as usize)?;
            push(AT_REDOX_INHERITED_SIGIGNMASK)?;
            #[cfg(target_pointer_width = "32")]
            {
                push((extrainfo.sigprocmask >> 32) as usize)?;
                push(AT_REDOX_INHERITED_SIGPROCMASK_HI)?;
            }
            push(extrainfo.sigprocmask as usize)?;
            push(AT_REDOX_INHERITED_SIGPROCMASK)?;

            push(extrainfo.umask as usize)?;
            push(AT_REDOX_UMASK)?;

            push(extrainfo.thr_fd)?;
            push(AT_REDOX_THR_FD)?;
            push(extrainfo.proc_fd)?;
            push(AT_REDOX_PROC_FD)?;
            push(extrainfo.ns_fd.unwrap_or(usize::MAX))?;
            push(AT_REDOX_NS_FD)?;
            push(extrainfo.cwd_fd.unwrap_or(usize::MAX))?;
            push(AT_REDOX_CWD_FD)?;
            push(extrainfo.filetable_fd.unwrap_or(usize::MAX))?;
            push(AT_REDOX_FILETABLE_FD)?;
        }

        push(0)?;

        for env in envs.iter().rev() {
            push(append(env)?)?;
        }

        push(0)?;

        for arg in args.iter().rev() {
            push(append(arg)?)?;
            argc += 1;
        }
    }

    push(argc)?;

    if let Ok(sighandler_fd) = thread_fd.dup_into_upper(b"sighandler") {
        let _ = sighandler_fd.write(&SetSighandlerData {
            user_handler: 0,
            excp_handler: 0,
            thread_control_addr: 0,
            proc_control_addr: 0,
        });
        // TODO: sync with procmgr
    }

    // TODO: Restore old name if exec failed?
    {
        let mut buf = [0; 32];
        let new_name = interp_override.as_ref().map_or(path, |o| &o.name);
        let len = new_name.len().min(32);
        buf[..len].copy_from_slice(&new_name[..len]);
        let _ = sys_call_wo(
            proc_fd.as_raw_fd(),
            &buf,
            CallFlags::empty(),
            &[ProcCall::Rename as u64],
        );
    }

    // TODO: Error handling
    let _ = sys_call(
        proc_fd.as_raw_fd(),
        CallFlags::empty(),
        &[ProcCall::DisableSetpgid as u64],
    );

    if interp_override.is_some() {
        let mmap_min_fd = grants_fd.dup_into_upper(b"mmap-min-addr")?;
        let _ = mmap_min_fd.write(&usize::to_ne_bytes(min_mmap_addr));
    }

    if let Some(abi_fd) = linux_abi_fd {
        let cfg = ferric_linux_abi::AbiConfig {
            abi: ferric_linux_abi::Abi::Linux,
            initial_brk: initial_brk as u64,
            umask: extrainfo.umask,
            ns_fd: extrainfo.ns_fd.map(|fd| fd as u64),
            cwd_fd: extrainfo.cwd_fd.map(|fd| fd as u64),
            proc_fd: Some(extrainfo.proc_fd as u64),
        };
        let wire = cfg.to_wire_extended(extrainfo.cwd);
        let _ = abi_fd.write(&wire)?;
    }

    let addrspace_selection_fd = thread_fd.dup_into_upper(b"current-addrspace")?;

    let _ = addrspace_selection_fd.write(&create_set_addr_space_buf(
        grants_fd.as_raw_fd(),
        base_addr + header.e_entry as usize,
        sp,
    ));

    // Close all O_CLOEXEC file descriptors. TODO: close_range?
    if extrainfo.same_process {
        // NOTE: This approach of implementing O_CLOEXEC will not work in multithreaded
        // scenarios. While execve() is undefined according to POSIX if there exist sibling
        // threads, it could still be allowed by keeping certain file descriptors and instead
        // set the active file table.
        let _siglock = crate::signal::tmp_disable_signals();
        let fds_to_close = {
            let guard = crate::current_filetable();
            let mut fds = alloc::vec::Vec::new();
            for (fd, flags) in guard.iter() {
                if fd == addrspace_selection_fd.as_raw_fd() {
                    continue; // Will be closed below
                }

                if flags & O_CLOEXEC == O_CLOEXEC || fd == image_file.as_raw_fd() {
                    fds.push(fd);
                }
            }

            fds
        };

        let fds_to_close_bytes: &[u8] = unsafe {
            core::slice::from_raw_parts(
                fds_to_close.as_ptr() as *mut u8,
                fds_to_close.len() * core::mem::size_of::<usize>(),
            )
        };

        {
            let filetable_fd = thread_fd.dup_into_upper(b"filetable-binary")?;
            let _ = filetable_fd.call_wo(
                fds_to_close_bytes,
                CallFlags::empty(),
                &[syscall::FileTableVerb::Close as u64],
            );
        }
        {
            let mut guard = crate::current_filetable();
            for fd in fds_to_close {
                let _ = guard.remove(fd);
            }
        }

        unsafe {
            deactivate_tcb(thread_fd)?;
        }

        let old_filetable_fd = {
            let mut guard = crate::current_filetable();
            guard.take()
        };
        drop(old_filetable_fd);

        // Dropping this FD will cause the address space switch.
        drop(addrspace_selection_fd);
        unreachable!();
    } else {
        Ok(None)
    }
}
fn write_usizes<const N: usize>(fd: &FdGuardUpper, usizes: [usize; N]) -> Result<usize> {
    fd.write(unsafe { plain::as_bytes(&usizes) })
}
pub fn mmap_remote(
    addrspace_fd: &FdGuardUpper,
    fd: &FdGuardUpper,
    offset: usize,
    dst_addr: usize,
    len: usize,
    flags: MapFlags,
) -> Result<usize> {
    write_usizes(
        addrspace_fd,
        [
            // op
            syscall::flag::ADDRSPACE_OP_MMAP,
            // fd
            fd.as_raw_fd(),
            // "offset"
            offset,
            // address
            dst_addr,
            // size
            len,
            // flags
            flags.bits(),
        ],
    )
}
/// Ferric Oxide pages of randomness in the stack top: 2^22 pages, 16 GiB, the same range Linux
/// uses on x86_64.
#[cfg(feature = "aslr")]
const STACK_RANDOM_PAGE_BITS: u32 = 22;

/// Where a new program's stack ends: [`STACK_TOP`], or with the `aslr` feature a random
/// page-aligned address up to 16 GiB below it, so a stack address in one process says nothing
/// about the next. Without a hardware random source it stays at [`STACK_TOP`].
fn stack_top() -> usize {
    #[cfg(feature = "aslr")]
    if let Some(pages) = ferric_hwrand::bits(STACK_RANDOM_PAGE_BITS) {
        // Below 2^22 by construction, so it fits and the product stays under 2^34.
        let pages = usize::try_from(pages).unwrap_or(0);
        return STACK_TOP - pages * PAGE_SIZE;
    }
    STACK_TOP
}

pub fn mmap_anon_remote(
    addrspace_fd: &FdGuardUpper,
    offset: usize,
    dst_addr: usize,
    len: usize,
    flags: MapFlags,
) -> Result<usize> {
    write_usizes(
        addrspace_fd,
        [
            // op
            syscall::flag::ADDRSPACE_OP_MMAP,
            // fd
            !0,
            // "offset"
            offset,
            // address
            dst_addr,
            // size
            len,
            // flags
            flags.bits(),
        ],
    )
}
pub fn mprotect_remote(
    addrspace_fd: &FdGuardUpper,
    addr: usize,
    len: usize,
    flags: MapFlags,
) -> Result<()> {
    write_usizes(
        addrspace_fd,
        [
            // op
            syscall::flag::ADDRSPACE_OP_MPROTECT,
            // address
            addr,
            // size
            len,
            // flags
            flags.bits(),
        ],
    )?;
    Ok(())
}
pub fn munmap_remote(addrspace_fd: &FdGuardUpper, addr: usize, len: usize) -> Result<()> {
    write_usizes(
        addrspace_fd,
        [
            // op
            syscall::flag::ADDRSPACE_OP_MUNMAP,
            // address
            addr,
            // size
            len,
        ],
    )?;
    Ok(())
}
pub fn munmap_transfer(
    src: &FdGuardUpper,
    dst: &FdGuardUpper,
    src_addr: usize,
    dst_addr: usize,
    len: usize,
    flags: MapFlags,
) -> Result<()> {
    write_usizes(
        dst,
        [
            // op
            syscall::flag::ADDRSPACE_OP_TRANSFER,
            // fd
            src.as_raw_fd(),
            // "offset" (source address)
            src_addr,
            // address
            dst_addr,
            // size
            len,
            // flags
            (flags | MapFlags::MAP_FIXED_NOREPLACE).bits(),
        ],
    )?;
    Ok(())
}
/// Ferric Oxide: tells the kernel that the ELF image at `path` was loaded with load bias `base`
/// into the address space `addrspace_fd` names, for `/scheme/sys/proc` (`kernel.sys_proc`), so
/// profilers can symbolize user addresses under ASLR. Best effort: a kernel without
/// `sys_proc` refuses the handle, and a path that is not UTF-8 or too long is not recorded.
pub fn record_image(addrspace_fd: &FdGuardUpper, base: usize, path: &[u8]) {
    image_call(addrspace_fd, ferric_procinfo::IMAGES_HANDLE, base, path);
}

/// Ferric Oxide: writes the image record of `base` and `path` to the address space's `handle`
/// (recording or unloading it). Best effort, as [`record_image`].
fn image_call(addrspace_fd: &FdGuardUpper, handle: &str, base: usize, path: &[u8]) {
    let Ok(path) = core::str::from_utf8(path) else {
        return;
    };
    let mut record = [0; ferric_procinfo::MAX_IMAGE_RECORD];
    let Ok(len) = (ferric_procinfo::ImageRecord {
        base: base as u64,
        path,
    })
    .encode(&mut record) else {
        return;
    };
    if let Ok(images) = addrspace_fd.dup(handle.as_bytes()) {
        let _ = images.write(&record[..len]);
    }
}

/// Ferric Oxide: [`record_image`] for the calling thread's own address space (`ld.so`'s
/// libraries).
pub fn record_own_image(base: usize, path: &[u8]) {
    own_image_call(ferric_procinfo::IMAGES_HANDLE, base, path);
}

/// Ferric Oxide: takes back the record [`record_own_image`] made of `base` and `path`, when
/// `ld.so` unmaps the library (`dlclose`).
pub fn unrecord_own_image(base: usize, path: &[u8]) {
    own_image_call(ferric_procinfo::IMAGES_UNLOAD_HANDLE, base, path);
}

/// Ferric Oxide: [`image_call`] for the calling thread's own address space.
fn own_image_call(handle: &str, base: usize, path: &[u8]) {
    // SAFETY: the TCB pointer is checked by `current`; the thread fd is only replaced while
    // ld.so sets up the final TCB, after every startup library is mapped, and a dlopen runs
    // on a thread whose TCB is complete.
    let Some(thread_fd) =
        (unsafe { crate::Tcb::current().and_then(|tcb| (*tcb.os_specific.thr_fd.get()).as_ref()) })
    else {
        return;
    };
    if let Ok(addrspace) = thread_fd.dup_into_upper(b"addrspace") {
        image_call(&addrspace, handle, base, path);
    }
}

fn pread_all(fd: &FdGuardUpper, offset: u64, buf: &mut [u8]) -> Result<()> {
    fd.lseek(offset as isize, SEEK_SET)?;

    let mut total_bytes_read = 0;

    while total_bytes_read < buf.len() {
        total_bytes_read += match fd.read(&mut buf[total_bytes_read..])? {
            0 => return Err(Error::new(ENOEXEC)),
            bytes_read => bytes_read,
        }
    }
    Ok(())
}

pub struct MmapGuard<'a> {
    fd: &'a FdGuardUpper,
    base: usize,
    size: usize,
}
impl<'a> MmapGuard<'a> {
    pub fn map(fd: &'a FdGuardUpper, map: &Map) -> Result<Self> {
        let base = unsafe { syscall::fmap(fd.as_raw_fd(), map)? };
        Ok(Self {
            fd,
            size: map.size,
            base,
        })
    }
    pub fn remap(&mut self, offset: usize, mut flags: MapFlags) -> Result<()> {
        flags.remove(MapFlags::MAP_FIXED_NOREPLACE);
        flags.insert(MapFlags::MAP_FIXED);

        let _new_base = unsafe {
            syscall::fmap(
                self.fd.as_raw_fd(),
                &Map {
                    offset,
                    size: self.size,
                    flags,
                    address: self.base,
                },
            )?
        };

        Ok(())
    }
    #[expect(clippy::mut_from_ref)]
    pub unsafe fn map_mut_anywhere(
        fd: &'a FdGuardUpper,
        offset: usize,
        size: usize,
    ) -> Result<(Self, &'a mut [u8])> {
        let mut this = Self::map(
            fd,
            &Map {
                size,
                offset,
                address: 0,
                flags: PROT_READ | PROT_WRITE,
            },
        )?;
        let slice = unsafe { &mut *this.as_mut_ptr_slice() };

        Ok((this, slice))
    }
    pub fn addr(&self) -> usize {
        self.base
    }
    #[expect(clippy::len_without_is_empty, reason = "this len() is not costly")]
    pub fn len(&self) -> usize {
        self.size
    }
    pub fn as_mut_ptr_slice(&mut self) -> *mut [u8] {
        core::ptr::slice_from_raw_parts_mut(self.base as *mut u8, self.size)
    }
    pub fn take(mut self) {
        self.size = 0;
    }
}
impl<'a> Drop for MmapGuard<'a> {
    fn drop(&mut self) {
        if self.size != 0 {
            let _ = unsafe { syscall::funmap(self.base, self.size) };
        }
    }
}

pub(crate) struct FileBufReader {
    fd: usize,
    buf: [u8; 8192],
    pos: usize,
    cap: usize,
}

impl FileBufReader {
    pub fn from_fd(fd: usize) -> FileBufReader {
        FileBufReader {
            fd,
            buf: [0; 8192],
            pos: 0,
            cap: 0,
        }
    }
}

impl FileBufReader {
    pub fn read_le_u64(&mut self) -> Result<Option<u64>> {
        if self.pos >= self.cap {
            debug_assert!(self.pos == self.cap);
            self.cap = syscall::read(self.fd, &mut self.buf)?;
            self.pos = 0;
        }

        if self.cap == 0 {
            return Ok(None);
        }

        if self.cap - self.pos < LENGTH_WORD_BYTES {
            unreachable!();
        }

        let num = decode_length_word(&self.buf[self.pos..self.pos + LENGTH_WORD_BYTES])
            .expect("an eight-byte length word always decodes");

        self.pos += LENGTH_WORD_BYTES;

        Ok(Some(num))
    }
}

/// The width in bytes of a little-endian `u64` length word.
const LENGTH_WORD_BYTES: usize = size_of::<u64>();

/// Decodes one little-endian `u64` length word from the start of `bytes`.
fn decode_length_word(bytes: &[u8]) -> Option<u64> {
    let bytes = bytes.get(..LENGTH_WORD_BYTES)?;
    Some(
        LittleEndian::<u64>::read_from_slice(bytes)
            .ok()?
            .to_native(),
    )
}
#[repr(transparent)]
pub struct FdGuard<const UPPER: bool = false> {
    fd: usize,
}
pub type FdGuardUpper = FdGuard<true>;
impl FdGuard<false> {
    #[inline]
    pub fn new(fd: usize) -> Self {
        Self { fd }
    }
    #[inline]
    pub fn open<T: AsRef<str>>(path: T, flags: usize) -> Result<Self> {
        open(path, flags).map(Self::new)
    }

    #[inline]
    pub fn open_into_upper<T: AsRef<str>>(path: T, flags: usize) -> Result<FdGuardUpper> {
        crate::sys::open_into_upper(path, flags)
            .map(FdGuard::new)?
            .to_upper()
    }

    #[inline]
    pub fn to_upper(self) -> Result<FdGuardUpper> {
        // Move to upper table if necessary
        let fd = if self.fd & syscall::UPPER_FDTBL_TAG == 0 {
            //TODO: use F_DUPFD_CLOEXEC?
            let fd = crate::sys::fcntl(self.fd, syscall::F_DUPFD, syscall::UPPER_FDTBL_TAG)?;
            drop(self);
            fd
        } else {
            self.take()
        };
        Ok(FdGuard::<true> { fd })
    }

    // Not implemented for UPPER to prevent misuse
    #[inline]
    pub fn as_c_fd(&self) -> Option<i32> {
        i32::try_from(self.fd).ok()
    }
}
impl<const UPPER: bool> FdGuard<UPPER> {
    #[inline]
    pub fn openat<T: AsRef<str>>(
        &self,
        path: T,
        flags: usize,
        fcntl_flags: usize,
    ) -> Result<FdGuard<false>> {
        crate::sys::openat(self.fd, path, flags, fcntl_flags).map(FdGuard::new)
    }
    #[inline]
    pub fn openat_into_upper<T: AsRef<str>>(
        &self,
        path: T,
        flags: usize,
        fcntl_flags: usize,
    ) -> Result<FdGuardUpper> {
        crate::sys::openat_into_upper(self.fd, path, flags, fcntl_flags)
            .map(FdGuard::new)?
            .to_upper()
    }

    #[inline]
    pub fn dup(&self, buf: &[u8]) -> Result<FdGuard<false>> {
        crate::sys::dup(self.fd, buf).map(FdGuard::new)
    }

    #[inline]
    pub fn dup_into_upper(&self, buf: &[u8]) -> Result<FdGuardUpper> {
        crate::sys::dup_into_upper(self.fd, buf)
            .map(FdGuard::new)?
            .to_upper()
    }

    #[inline]
    pub fn fcntl(&self, cmd: usize, arg: usize) -> Result<usize> {
        crate::sys::fcntl(self.fd, cmd, arg)
    }

    #[inline]
    pub fn fstat(&self, stat: &mut syscall::Stat) -> Result<usize> {
        fstat(self.fd, stat)
    }

    #[inline]
    pub fn lseek(&self, offset: isize, whence: usize) -> Result<usize> {
        syscall::lseek(self.fd, offset, whence)
    }

    #[inline]
    pub fn read(&self, buf: &mut [u8]) -> Result<usize> {
        syscall::read(self.fd, buf)
    }

    #[inline]
    pub fn write(&self, buf: &[u8]) -> Result<usize> {
        syscall::write(self.fd, buf)
    }

    #[inline]
    pub fn call_ro(&self, payload: &mut [u8], flags: CallFlags, metadata: &[u64]) -> Result<usize> {
        crate::sys::sys_call_ro(self.fd, payload, flags, metadata)
    }

    #[inline]
    pub fn call_wo(&self, payload: &[u8], flags: CallFlags, metadata: &[u64]) -> Result<usize> {
        crate::sys::sys_call_wo(self.fd, payload, flags, metadata)
    }

    #[inline]
    pub fn call_rw(&self, payload: &mut [u8], flags: CallFlags, metadata: &[u64]) -> Result<usize> {
        crate::sys::sys_call_rw(self.fd, payload, flags, metadata)
    }

    #[inline]
    pub fn as_raw_fd(&self) -> usize {
        self.fd
    }

    #[inline]
    pub fn take(self) -> usize {
        let fd = self.fd;
        core::mem::forget(self);
        fd
    }
}
impl<const UPPER: bool> Drop for FdGuard<UPPER> {
    #[inline]
    fn drop(&mut self) {
        let _ = crate::sys::close(self.fd);
    }
}
impl Debug for FdGuard<false> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "[fd {}]", self.fd)
    }
}
impl Debug for FdGuardUpper {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "[fd upper {}]", self.fd & !syscall::UPPER_FDTBL_TAG)
    }
}
pub fn create_set_addr_space_buf(
    space: usize,
    ip: usize,
    sp: usize,
) -> [u8; size_of::<usize>() * 3] {
    let mut buf = [0u8; size_of::<usize>() * 3];
    buf.copy_from_slice([space, sp, ip].map(usize::to_ne_bytes).as_flattened());
    buf
}
pub fn create_set_addr_space_buf_for_fork(
    space: usize,
    ip: usize,
    sp: usize,
    arg1: usize,
) -> [u8; size_of::<usize>() * 4] {
    let mut buf = [0u8; size_of::<usize>() * 4];
    buf.copy_from_slice([space, sp, ip, arg1].map(usize::to_ne_bytes).as_flattened());
    buf
}

/// Spawns a new context which will not share the same address space as the current one. File
/// descriptors from other schemes are reobtained with `dup`, and grants referencing such file
/// descriptors are reobtained through `fmap`. Other mappings are kept but duplicated using CoW.
pub fn fork_impl(args: &ForkArgs<'_>) -> Result<usize> {
    let old_mask = crate::signal::get_sigmask()?;
    let pid = unsafe {
        Error::demux(__relibc_internal_fork_wrapper(
            core::ptr::from_ref::<ForkArgs>(args) as usize,
        ))?
    };

    if pid == 0 {
        crate::signal::set_sigmask(Some(old_mask), None)?;
    }
    Ok(pid)
}

pub enum ForkArgs<'a> {
    Init {
        this_thr_fd: &'a FdGuardUpper,
        auth: &'a FdGuard,
        name: &'a str,
    },
    Managed,
}

pub fn fork_inner(initial_rsp: *mut usize, args: &ForkArgs) -> Result<usize> {
    let (cur_filetable_fd, new_filetable_fd, new_proc_fd, new_thr_fd, new_pid);

    {
        let cur_thr_fd = match args {
            ForkArgs::Init { this_thr_fd, .. } => this_thr_fd,
            ForkArgs::Managed => RtTcb::current().thread_fd(),
        };
        let NewChildProc {
            proc_fd,
            thr_fd,
            pid,
        } = new_child_process(args)?;
        new_proc_fd = proc_fd;
        new_thr_fd = thr_fd;
        new_pid = pid;

        // Copy existing files into new file table, but do not reuse the same file table (i.e. new
        // parent FDs will not show up for the child).
        let scratchpad = {
            cur_filetable_fd = cur_thr_fd.dup_into_upper(b"filetable-binary")?;
            new_filetable_fd = cur_filetable_fd.dup_into_upper(b"copy")?;

            // This must be done before the address space is copied.
            let proc_fd = new_proc_fd.as_ref().map_or(usize::MAX, |p| p.as_raw_fd());
            //let _ = syscall::write(1, alloc::format!("FDTBL{}PROC{}THR{}\n", *cur_filetable_fd, proc_fd, *new_thr_fd).as_bytes());

            ForkScratchpad {
                cur_filetable_fd: cur_filetable_fd.as_raw_fd(),
                new_filetable_fd: new_filetable_fd.as_raw_fd(),
                new_proc_fd: proc_fd,
                new_thr_fd: new_thr_fd.as_raw_fd(),
            }
        };
        #[cfg(any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        ))]
        let arg1 = {
            // The child reads this stack slot from the cloned address space.
            // Make the pointer escape before cloning so its fields are stored.
            let scratchpad_ptr: *const ForkScratchpad =
                core::hint::black_box(&raw const scratchpad);
            scratchpad_ptr as usize
        };
        #[cfg(target_arch = "x86")]
        unsafe {
            let scratchpad_ptr = initial_rsp.cast::<ForkScratchpad>();
            scratchpad_ptr.write(scratchpad);
        }

        // CoW-duplicate address space.
        {
            let new_addr_space_sel_fd = new_thr_fd.dup_into_upper(b"current-addrspace")?;

            let cur_addr_space_fd = cur_thr_fd.dup_into_upper(b"addrspace")?;
            let new_addr_space_fd = cur_addr_space_fd.dup_into_upper(b"exclusive")?;

            let mut grant_desc_buf = [GrantDesc::default(); 16];
            loop {
                let bytes_read = {
                    let buf = unsafe {
                        core::slice::from_raw_parts_mut(
                            grant_desc_buf.as_mut_ptr().cast(),
                            grant_desc_buf.len() * size_of::<GrantDesc>(),
                        )
                    };
                    cur_addr_space_fd.read(buf)?
                };
                if bytes_read == 0 {
                    break;
                }

                let grants = &grant_desc_buf[..bytes_read / size_of::<GrantDesc>()];

                for grant in grants {
                    if !grant.flags.contains(GrantFlags::GRANT_SCHEME)
                        || !grant.flags.contains(GrantFlags::GRANT_SHARED)
                    {
                        continue;
                    }

                    let buf;

                    // TODO: write! using some #![no_std] Cursor type (tracking the length)?
                    #[cfg(target_pointer_width = "64")]
                    {
                        //buf = *b"grant-fd-AAAABBBBCCCCDDDD";
                        //write!(&mut buf, "grant-fd-{:>016x}", grant.base).unwrap();
                        buf = alloc::format!("grant-fd-{:>016x}", grant.base).into_bytes();
                    }

                    #[cfg(target_pointer_width = "32")]
                    {
                        //buf = *b"grant-fd-AAAABBBB";
                        //write!(&mut buf[..], "grant-fd-{:>08x}", grant.base).unwrap();
                        buf = alloc::format!("grant-fd-{:>08x}", grant.base).into_bytes();
                    }

                    let grant_fd = cur_addr_space_fd.dup_into_upper(&buf)?;

                    let mut flags = MAP_SHARED | MAP_FIXED_NOREPLACE;

                    flags.set(PROT_READ, grant.flags.contains(GrantFlags::GRANT_READ));
                    flags.set(PROT_WRITE, grant.flags.contains(GrantFlags::GRANT_WRITE));
                    flags.set(PROT_EXEC, grant.flags.contains(GrantFlags::GRANT_EXEC));

                    mmap_remote(
                        &new_addr_space_fd,
                        &grant_fd,
                        grant.offset as usize,
                        grant.base,
                        grant.size,
                        flags,
                    )?;
                }
            }
            #[cfg(any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "riscv64"
            ))]
            let buf = create_set_addr_space_buf_for_fork(
                new_addr_space_fd.as_raw_fd(),
                __relibc_internal_fork_ret as *const () as usize,
                initial_rsp as usize,
                arg1,
            );
            #[cfg(target_arch = "x86")]
            let buf = create_set_addr_space_buf(
                new_addr_space_fd.as_raw_fd(),
                __relibc_internal_fork_ret as *const () as usize,
                initial_rsp as usize,
            );
            new_addr_space_sel_fd.write(&buf)?;
            // Keep the stack slot live until the child address space owns it.
            #[cfg(any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "riscv64"
            ))]
            core::hint::black_box(&scratchpad);
        }
        {
            // Reuse the same sigaltstack and signal entry (all memory will be re-mapped CoW later).
            //
            // Do this after the address space is cloned, since the kernel will get a shared
            // reference to the TCB and whatever pages stores the signal proc control struct.
            {
                let new_sighandler_fd = new_thr_fd.dup_into_upper(b"sighandler")?;
                new_sighandler_fd.write(&crate::signal::current_setsighandler_struct())?;
            }
            if let Some(ref proc_fd) = new_proc_fd {
                sys_call(
                    proc_fd.as_raw_fd(),
                    CallFlags::empty(),
                    &[ProcCall::SyncSigPctl as u64],
                )?;
                sys_call(
                    new_thr_fd.as_raw_fd(),
                    CallFlags::empty(),
                    &[ThreadCall::SyncSigTctl as u64],
                )?;
            }
        }
        {
            // Copy environment registers.
            let cur_env_regs_fd = cur_thr_fd.dup_into_upper(b"regs/env")?;
            let new_env_regs_fd = new_thr_fd.dup_into_upper(b"regs/env")?;

            let mut env_regs = syscall::EnvRegisters::default();
            cur_env_regs_fd.read(&mut env_regs)?;
            new_env_regs_fd.write(&env_regs)?;
        }
    }
    // TODO: This shouldn't be opt-in, make sure in the kernel that userspace can't create cyclic
    // references to leak fds.
    let (new_filetable_weak_fd, new_filetable_fd_idx) = {
        // TODO: Use file descriptor forwarding or something similar to avoid copying the file
        // table in the kernel.
        let new_filetable_sel_fd = new_thr_fd.dup_into_upper(b"current-filetable")?;
        new_filetable_sel_fd.write(&usize::to_ne_bytes(new_filetable_fd.as_raw_fd()))?;
        // downgrade to a kernel handle with only a Weak reference to the FdTbl
        let weak = new_filetable_fd.dup_into_upper(b"refresh")?;
        let new_filetable_fd_idx = new_filetable_fd.as_raw_fd();

        drop(new_filetable_fd);
        (weak, new_filetable_fd_idx)
    };

    new_filetable_weak_fd.call_wo(
        &new_filetable_weak_fd.as_raw_fd().to_ne_bytes(),
        syscall::CallFlags::FD,
        &[new_filetable_fd_idx as u64],
    )?;

    let start_fd = new_thr_fd.dup_into_upper(b"start")?;
    start_fd.write(&[0])?;
    Ok(new_pid)
}

pub struct NewChildProc {
    pub proc_fd: Option<FdGuardUpper>,

    pub thr_fd: FdGuardUpper,
    pub pid: usize,
}

pub fn new_child_process(args: &ForkArgs<'_>) -> Result<NewChildProc> {
    match *args {
        ForkArgs::Managed => {
            let proc_info = crate::static_proc_info();
            let this_proc_fd = proc_info
                .proc_fd
                .as_ref()
                .expect("cannot use ForkArgs::Managed without an existing proc info");
            let child_proc_fd = this_proc_fd.dup_into_upper(b"fork")?;
            let only_thread_fd = child_proc_fd.dup_into_upper(b"thread-0")?;
            let meta = read_proc_meta(&child_proc_fd)?;
            Ok(NewChildProc {
                proc_fd: Some(child_proc_fd),
                thr_fd: only_thread_fd,
                pid: meta.pid as usize,
            })
        }
        #[cfg(feature = "proc")]
        ForkArgs::Init { .. } => unreachable!(),

        #[cfg(not(feature = "proc"))]
        ForkArgs::Init {
            this_thr_fd: _,
            auth,
            name,
        } => {
            let thr_fd = auth.dup_into_upper(b"new-context")?;
            let buf = syscall::ProcSchemeAttrs {
                pid: 0,
                euid: 0,
                egid: 0,
                prio: !0, // Value is overwritten later
                debug_name: {
                    let mut buf = [0; 32];
                    let len = name.len().min(buf.len());
                    buf[..len].copy_from_slice(&name.as_bytes()[..len]);
                    buf
                },
            };
            let attr_fd = thr_fd
                .dup_into_upper(alloc::format!("auth-{}-attrs", auth.as_raw_fd()).as_bytes())?;
            attr_fd.write(&buf)?;
            Ok(NewChildProc {
                thr_fd,
                pid: 1, // dummy fd to distinguish child from parent
                proc_fd: None,
            })
        }
    }
}

pub unsafe fn make_init(proc_cap: usize) -> (&'static FdGuardUpper, &'static FdGuardUpper) {
    let proc_fd = FdGuard::new(
        crate::sys::openat_into_upper(proc_cap, "init", 0, 0).expect("failed to create init"),
    )
    .to_upper()
    .unwrap();

    crate::sys::sys_call_wo(
        proc_fd.as_raw_fd(),
        &RtTcb::current()
            .thread_fd()
            .dup_into_upper(&[])
            .unwrap()
            .take()
            .to_ne_bytes(),
        syscall::CallFlags::FD,
        &[],
    )
    .expect("failed to assign current thread to init process");

    let managed_thr_fd = proc_fd
        .dup_into_upper(b"thread-0")
        .expect("failed to get managed thread for init");

    let managed_thr_fd = unsafe { (*RtTcb::current().thr_fd.get()).insert(managed_thr_fd) };

    unsafe {
        STATIC_PROC_INFO.get().write(crate::StaticProcInfo {
            pid: 1,
            proc_fd: Some(proc_fd),
        })
    };
    *DYNAMIC_PROC_INFO.lock() = crate::DynamicProcInfo {
        pgid: 1,
        ruid: 0,
        euid: 0,
        suid: 0,
        rgid: 0,
        egid: 0,
        sgid: 0,
        ns_fd: None,
    };
    (
        unsafe { (*STATIC_PROC_INFO.get()).proc_fd.as_ref().unwrap() },
        managed_thr_fd,
    )
}
pub(crate) static STATIC_PROC_INFO: SyncUnsafeCell<StaticProcInfo> =
    SyncUnsafeCell::new(StaticProcInfo {
        pid: 0,
        proc_fd: None,
    });

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_word_has_literal_little_endian_bytes() {
        let fixture = [0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01];
        assert_eq!(decode_length_word(&fixture), Some(0x0102_0304_0506_0708));
        assert_eq!(decode_length_word(&fixture[..LENGTH_WORD_BYTES - 1]), None);
        assert_eq!(
            LittleEndian::<u64>::from(0x0102_0304_0506_0708)
                .to_bits()
                .to_ne_bytes(),
            fixture
        );
        assert_eq!(size_of::<LittleEndian<u64>>(), LENGTH_WORD_BYTES);
    }
}
