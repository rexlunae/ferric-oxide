#![no_std]
#![cfg_attr(any(target_arch = "riscv64", target_os = "uefi"), no_main)]

extern crate alloc;

// Host test builds have no UEFI console; route console macros to the host's std.
#[cfg(all(
    any(test, doc),
    not(any(target_os = "uefi", target_os = "none", target_arch = "riscv64"))
))]
extern crate std;
#[cfg(all(
    any(test, doc),
    not(any(target_os = "uefi", target_os = "none", target_arch = "riscv64"))
))]
macro_rules! print {
    ($($arg:tt)*) => { ::std::print!($($arg)*) };
}
#[cfg(all(
    any(test, doc),
    not(any(target_os = "uefi", target_os = "none", target_arch = "riscv64"))
))]
macro_rules! println {
    ($($arg:tt)*) => { ::std::println!($($arg)*) };
}

#[cfg(any(target_arch = "riscv64", target_os = "uefi"))]
#[macro_use]
extern crate uefi_std as std;

use alloc::{format, string::String, vec, vec::Vec};
use core::{
    cmp,
    fmt::{self, Write},
    mem, ptr, slice, str,
};
use ferric_abi::boot_env::{
    self, EnvBuf, FERRIC_BOOT_RESOLUTION, FERRIC_KERNEL, Kernel, Resolution,
};
use redoxfs::{Disk, Node, TreeData};
use simple_endian::{BigEndian, FromSlice, LittleEndian};

use self::arch::{paging_create, paging_framebuffer};
use self::os::{Os, OsHwDesc, OsKey, OsMemoryEntry, OsMemoryKind, OsVideoMode};

#[macro_use]
mod os;

mod arch;
mod editor;
// Ferric Oxide: boot environment presets from QEMU's fw_cfg device.
#[cfg(all(feature = "fw_cfg_env", target_arch = "x86_64", target_os = "uefi"))]
mod fw_cfg;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod kaslr;
mod logger;
// The BIOS build's COM ports; UEFI builds write through the firmware console.
#[cfg(all(target_arch = "x86", target_os = "none", feature = "serial_debug"))]
mod serial_16550;

const KIBI: usize = 1024;
const MIBI: usize = KIBI * KIBI;

/// The highest physical address the bootloader addresses.
///
/// The paging code identity maps this much memory and the allocator will not
/// place a buffer above it, so both use this one number. The bootloader loads
/// the whole disk image below the bound, which means an image larger than it
/// cannot boot: it has to stay above the largest live disk with room for the
/// firmware, the kernel and the tables built while loading.
pub(crate) const MAX_PHYSICAL_ADDRESS: u64 = 0x4_0000_0000;

/// The same bound, but never above what this architecture identity-maps.
///
/// The page tables are built before the kernel runs and only cover
/// [`MAX_PHYSICAL_ADDRESS`] on x86_64. aarch64 and the RISC-V maps still cover
/// 8 GiB, so a buffer allocated above that would be unmapped when the kernel
/// takes over and entry would fault. Ask for the smaller of the two instead of
/// growing three page-table builders that only a real boot can check.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub(crate) const ALLOCATION_LIMIT: u64 = 0x2_0000_0000;
#[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
pub(crate) const ALLOCATION_LIMIT: u64 = MAX_PHYSICAL_ADDRESS;

//TODO: allocate this in a more reasonable manner
static mut AREAS: [OsMemoryEntry; 1024] = [OsMemoryEntry {
    base: 0,
    size: 0,
    kind: OsMemoryKind::Null,
}; 1024];
static mut AREAS_LEN: usize = 0;

pub fn area_add(area: OsMemoryEntry) {
    #[allow(static_mut_refs)]
    unsafe {
        for existing_area in &mut AREAS[0..AREAS_LEN] {
            if existing_area.kind == area.kind {
                if existing_area.base.unchecked_add(existing_area.size) == area.base {
                    existing_area.size += area.size;
                    return;
                }
                if area.base.unchecked_add(area.size) == existing_area.base {
                    existing_area.size += area.size;
                    existing_area.base = area.base;
                    return;
                }
            }
        }
        *AREAS.get_mut(AREAS_LEN).expect("AREAS overflowed!") = area;
        AREAS_LEN += 1;
    }
}

pub static mut KERNEL_64BIT: bool = false;

pub static mut LIVE_OPT: Option<(u64, &'static [u8])> = None;

struct SliceWriter<'a> {
    slice: &'a mut [u8],
    i: usize,
}

impl SliceWriter<'_> {
    /// Ferric Oxide: appends `bytes`, as far as they fit.
    fn write_bytes(&mut self, bytes: &[u8]) -> fmt::Result {
        for &b in bytes {
            if let Some(slice_b) = self.slice.get_mut(self.i) {
                *slice_b = b;
                self.i += 1;
            } else {
                return Err(fmt::Error);
            }
        }
        Ok(())
    }

    /// Ferric Oxide: what has been written so far.
    fn written(&self) -> &[u8] {
        &self.slice[..self.i]
    }
}

impl<'a> Write for SliceWriter<'a> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_bytes(s.as_bytes())
    }
}

/// Ferric Oxide: room for the preset lines, a whole preset file plus the `FERRIC_KERNEL` line
/// the menu's 't' key may add.
const PRESET_CAPACITY: usize = boot_env::MAX_PRESET_BYTES + 64;

/// What the resolution menu decides besides each output's mode.
struct Menu<'a> {
    /// Copy the whole file system into memory and boot from that ('l').
    live: bool,
    /// Open the environment editor once the modes are chosen ('e').
    edit_env: bool,
    /// Ferric Oxide: `FERRIC_BOOT_RESOLUTION`; `auto` skips the menu.
    resolution: Resolution,
    /// Ferric Oxide: whether the image has the trace-mode kernel, which 't' selects.
    trace_kernel: bool,
    /// Ferric Oxide: the preset environment lines, written after the bootloader's own keys.
    /// 't' sets or removes `FERRIC_KERNEL` here.
    preset: EnvBuf<'a>,
}

impl Menu<'_> {
    /// Ferric Oxide: the kernel the preset selects, for the menu to show. An invalid value
    /// shows as the normal kernel; it stops the boot once the environment is final.
    fn kernel(&self) -> Kernel {
        Kernel::from_env(self.preset.as_bytes()).unwrap_or_default()
    }

    /// Ferric Oxide: switches between the trace-mode kernel and the normal one.
    fn toggle_trace_kernel(&mut self) {
        if self.kernel() == Kernel::Trace {
            self.preset.remove(FERRIC_KERNEL);
        } else if let Err(err) = self
            .preset
            .set(FERRIC_KERNEL, Kernel::Trace.name().as_bytes())
        {
            log::warn!("{FERRIC_KERNEL} not changed: {err}");
        }
    }

    /// Ferric Oxide: the menu line for 't'.
    fn print_trace_kernel(&self) {
        if self.kernel() == Kernel::Trace {
            println!("Press t to disable the trace kernel");
        } else {
            println!("Press t to  enable the trace kernel");
        }
    }
}

#[allow(dead_code)]
#[derive(Debug)]
#[repr(C, packed(8))]
pub struct KernelArgs {
    kernel_base: u64,
    kernel_size: u64,
    stack_base: u64,
    stack_size: u64,
    env_base: u64,
    env_size: u64,

    /// The base pointer to the saved RSDP.
    ///
    /// This field can be NULL, and if so, the system has not booted with UEFI or in some other way
    /// retrieved the RSDPs. The kernel or a userspace driver will thus try searching the BIOS
    /// memory instead. On UEFI systems, searching is not guaranteed to actually work though.
    acpi_rsdp_base: u64,
    /// The size of the RSDP region.
    acpi_rsdp_size: u64,

    areas_base: u64,
    areas_size: u64,

    bootstrap_base: u64,
    bootstrap_size: u64,
}

fn select_mode(os: &impl Os, output_i: usize, menu: &mut Menu<'_>) -> Option<OsVideoMode> {
    let mut modes = Vec::new();
    for mode in os.video_modes(output_i) {
        let mut aspect_w = mode.width;
        let mut aspect_h = mode.height;
        for i in 2..cmp::min(aspect_w / 2, aspect_h / 2) {
            while aspect_w % i == 0 && aspect_h % i == 0 {
                aspect_w /= i;
                aspect_h /= i;
            }
        }

        modes.push((
            mode,
            format!(
                "{:>4}x{:<4} {:>3}:{:<3}",
                mode.width, mode.height, aspect_w, aspect_h
            ),
        ));
    }

    if modes.is_empty() {
        return None;
    }

    // Sort modes by pixel area, reversed
    modes.sort_by(|a, b| (b.0.width * b.0.height).cmp(&(a.0.width * a.0.height)));

    // Set selected based on best resolution
    print!("Output {}", output_i);
    let mut selected = modes.first().map_or(0, |x| x.0.id);
    if let Some((best_width, best_height)) = os.best_resolution(output_i) {
        print!(", best resolution: {}x{}", best_width, best_height);
        for (mode, _text) in modes.iter() {
            if mode.width == best_width && mode.height == best_height {
                selected = mode.id;
                break;
            }
        }
    }
    println!();

    // Ferric Oxide: FERRIC_BOOT_RESOLUTION=auto takes the mode the menu would highlight first,
    // without waiting for a key.
    if menu.resolution == Resolution::Auto {
        let mode = modes
            .iter()
            .find(|(mode, _text)| mode.id == selected)
            .map(|(mode, _text)| *mode);
        if let Some(mode) = mode {
            println!(
                "{}={}: {}x{}",
                FERRIC_BOOT_RESOLUTION,
                Resolution::Auto.name(),
                mode.width,
                mode.height
            );
        }
        return mode;
    }

    println!("Arrow keys and enter select mode");
    let live_mode = os.get_text_position();
    if menu.live {
        println!("Press l to disable live mode");
    } else {
        println!("Press l to  enable live mode");
    }
    let trace_line = os.get_text_position();
    if menu.trace_kernel {
        menu.print_trace_kernel();
    }
    println!("Press e to edit boot environment");
    println!();
    print!(" ");

    let (off_x, off_y) = os.get_text_position();
    let rows = 12;
    let mut mode_opt = None;
    while !modes.is_empty() {
        let mut row = 0;
        let mut col = 0;
        for (mode, text) in modes.iter() {
            if row >= rows {
                col += 1;
                row = 0;
            }

            os.set_text_position(off_x + col * 20, off_y + row);
            os.set_text_highlight(mode.id == selected);

            print!("{}", text);

            row += 1;
        }

        // Read keypress
        match os.get_key() {
            OsKey::Left => {
                if let Some(mut mode_i) = modes.iter().position(|x| x.0.id == selected) {
                    if mode_i < rows {
                        while mode_i < modes.len() {
                            mode_i += rows;
                        }
                    }
                    mode_i -= rows;
                    if let Some(new) = modes.get(mode_i) {
                        selected = new.0.id;
                    }
                }
            }
            OsKey::Right => {
                if let Some(mut mode_i) = modes.iter().position(|x| x.0.id == selected) {
                    mode_i += rows;
                    if mode_i >= modes.len() {
                        mode_i %= rows;
                    }
                    if let Some(new) = modes.get(mode_i) {
                        selected = new.0.id;
                    }
                }
            }
            OsKey::Up => {
                if let Some(mut mode_i) = modes.iter().position(|x| x.0.id == selected) {
                    if mode_i % rows == 0 {
                        mode_i += rows;
                        if mode_i > modes.len() {
                            mode_i = modes.len();
                        }
                    }
                    mode_i -= 1;
                    if let Some(new) = modes.get(mode_i) {
                        selected = new.0.id;
                    }
                }
            }
            OsKey::Down => {
                if let Some(mut mode_i) = modes.iter().position(|x| x.0.id == selected) {
                    mode_i += 1;
                    if mode_i % rows == 0 {
                        mode_i -= rows;
                    }
                    if mode_i >= modes.len() {
                        mode_i = mode_i - mode_i % rows;
                    }
                    if let Some(new) = modes.get(mode_i) {
                        selected = new.0.id;
                    }
                }
            }
            OsKey::Enter => {
                if let Some(mode_i) = modes.iter().position(|x| x.0.id == selected) {
                    if let Some((mode, _text)) = modes.get(mode_i) {
                        mode_opt = Some(*mode);
                    }
                }
                break;
            }
            OsKey::Char('l') => {
                menu.live = !menu.live;
                os.set_text_position(live_mode.0, live_mode.1);
                if menu.live {
                    println!("Press l to disable live mode");
                } else {
                    println!("Press l to  enable live mode");
                }
            }
            OsKey::Char('t') if menu.trace_kernel => {
                menu.toggle_trace_kernel();
                os.set_text_position(trace_line.0, trace_line.1);
                menu.print_trace_kernel();
            }
            OsKey::Char('e') => {
                if let Some(mode_i) = modes.iter().position(|x| x.0.id == selected) {
                    if let Some((mode, _text)) = modes.get(mode_i) {
                        menu.edit_env = true;
                        mode_opt = Some(*mode);
                    }
                }
                break;
            }
            _ => (),
        }
    }

    os.set_text_position(0, off_y + rows);
    os.set_text_highlight(false);
    println!();

    mode_opt
}

fn redoxfs<O: Os>(os: &O) -> (redoxfs::FileSystem<O::D>, Option<&'static [u8]>) {
    let attempts = 10;
    for attempt in 0..=attempts {
        let mut password_opt = None;
        if attempt > 0 {
            print!("\rRedoxFS password ({}/{}): ", attempt, attempts);

            let mut password = String::new();

            loop {
                match os.get_key() {
                    OsKey::Backspace | OsKey::Delete => {
                        if !password.is_empty() {
                            print!("\x08 \x08");
                            password.pop();
                        }
                    }
                    OsKey::Char(c) => {
                        print!("*");
                        password.push(c)
                    }
                    OsKey::Enter => break,
                    _ => (),
                }
            }

            // Erase password information
            while os.get_text_position().0 > 0 {
                print!("\x08 \x08");
            }

            if !password.is_empty() {
                password_opt = Some(password);
            }
        }
        match os.filesystem(password_opt.as_ref().map(|x| x.as_bytes())) {
            Ok(fs) => {
                return (
                    fs,
                    password_opt.map(|password| {
                        // Copy password to page aligned memory
                        let password_size = password.len();
                        let password_base = os.alloc_zeroed_page_aligned(password_size);

                        area_add(OsMemoryEntry {
                            base: password_base as u64,
                            size: password_size as u64,
                            kind: OsMemoryKind::Reserved,
                        });

                        unsafe {
                            ptr::copy(password.as_ptr(), password_base, password_size);
                            slice::from_raw_parts(password_base, password_size)
                        }
                    }),
                );
            }
            Err(err) => match err.errno {
                // Incorrect password, try again
                syscall::ENOKEY => (),
                _ => {
                    panic!("Failed to open RedoxFS: {}", err);
                }
            },
        }
    }
    panic!("RedoxFS out of unlock attempts");
}

#[derive(PartialEq)]
enum Filetype {
    Elf,
    Initfs,
}
fn load_to_memory<O: Os>(
    os: &O,
    fs: &mut redoxfs::FileSystem<O::D>,
    path: &str,
    filetype: Filetype,
) -> &'static mut [u8] {
    fs.tx(|tx| {
        let mut node = None;
        for component in path.split('/') {
            node = Some(
                tx.find_node(
                    node.map_or(redoxfs::TreePtr::root(), |node: TreeData<Node>| node.ptr()),
                    component,
                )
                .unwrap_or_else(|err| panic!("Failed to find {component}: {err}")),
            );
        }
        let node = node.unwrap();

        let size = node.data().size();

        print!("{}: 0/{} MiB", path, size / MIBI as u64);

        let ptr = os.alloc_zeroed_page_aligned(size as usize);
        if ptr.is_null() {
            panic!("Failed to allocate memory for {}", path);
        }

        let slice = unsafe { slice::from_raw_parts_mut(ptr, size as usize) };

        let mut i = 0;
        for chunk in slice.chunks_mut(MIBI) {
            print!("\r{}: {}/{} MiB", path, i / MIBI as u64, size / MIBI as u64);
            i += tx
                .read_node_inner(&node, i, chunk)
                .unwrap_or_else(|err| panic!("Failed to read `{}` file: {}", path, err))
                as u64;
        }
        println!("\r{}: {}/{} MiB", path, i / MIBI as u64, size / MIBI as u64);

        if filetype == Filetype::Elf {
            let magic = &slice[..4];
            if magic != b"\x7FELF" {
                panic!("{} has invalid magic number {:#X?}", path, magic);
            }
        } else if filetype == Filetype::Initfs {
            let magic = &slice[..8];
            if magic != b"RedoxFtw" {
                panic!("{} has invalid magic number {:#X?}", path, magic);
            }
        }

        Ok(slice)
    })
    .unwrap_or_else(|err| {
        panic!(
            "RedoxFS transaction failed while loading `{}`: {}",
            path, err
        )
    })
}

/// Ferric Oxide: whether the file system has `path`. A read error is logged and counts as
/// missing.
fn file_exists<D: Disk>(fs: &mut redoxfs::FileSystem<D>, path: &str) -> bool {
    let found = fs.tx(|tx| {
        let mut node = redoxfs::TreePtr::root();
        for component in path.split('/') {
            match tx.find_node(node, component) {
                Ok(found) => node = found.ptr(),
                Err(err) if err.errno == syscall::ENOENT => return Ok(false),
                Err(err) => return Err(err),
            }
        }
        Ok(true)
    });
    found.unwrap_or_else(|err| {
        log::warn!("cannot look for {path}: {err}");
        false
    })
}

/// Ferric Oxide: the kernel `FERRIC_KERNEL` selects in the final boot environment `env`, given
/// whether the image has the trace-mode kernel.
///
/// # Panics
/// When the value is not a kernel's name, or names the trace-mode kernel in an image without
/// it: the boot stops rather than load a kernel nobody asked for.
fn selected_kernel(env: &[u8], have_trace_kernel: bool) -> Kernel {
    let kernel = Kernel::from_env(env).unwrap_or_else(|err| {
        let value = boot_env::value(env, FERRIC_KERNEL).unwrap_or_default();
        panic!(
            "{FERRIC_KERNEL}={}: {err}; not booting",
            str::from_utf8(value).unwrap_or("(not UTF-8)")
        )
    });
    if kernel == Kernel::Trace && !have_trace_kernel {
        panic!(
            "{FERRIC_KERNEL}={}: {} is not in this image (kernel.trace_mode builds it); not booting another kernel",
            kernel.name(),
            kernel.path()
        );
    }
    kernel
}

fn elf_entry(data: &[u8]) -> (u64, bool) {
    match (data[4], data[5]) {
        // 32-bit, little endian
        (1, 1) => (
            LittleEndian::<u32>::read_from_slice(&data[0x18..0x18 + 4])
                .expect("conversion cannot fail")
                .to_native() as u64,
            false,
        ),
        // 32-bit, big endian
        (1, 2) => (
            BigEndian::<u32>::read_from_slice(&data[0x18..0x18 + 4])
                .expect("conversion cannot fail")
                .to_native() as u64,
            false,
        ),
        // 64-bit, little endian
        (2, 1) => (
            LittleEndian::<u64>::read_from_slice(&data[0x18..0x18 + 8])
                .expect("conversion cannot fail")
                .to_native(),
            true,
        ),
        // 64-bit, big endian
        (2, 2) => (
            BigEndian::<u64>::read_from_slice(&data[0x18..0x18 + 8])
                .expect("conversion cannot fail")
                .to_native(),
            true,
        ),
        (ei_class, ei_data) => {
            panic!("Unsupported ELF EI_CLASS {} EI_DATA {}", ei_class, ei_data);
        }
    }
}

fn main(os: &impl Os) -> (usize, u64, KernelArgs) {
    println!(
        "Redox OS Bootloader {} on {}",
        env!("CARGO_PKG_VERSION"),
        os.name()
    );

    let hwdesc = os.hwdesc();
    println!("Hardware descriptor: {:x?}", hwdesc);
    let (acpi_rsdp_base, acpi_rsdp_size) = match hwdesc {
        OsHwDesc::Acpi(base, size) => (base, size),
        #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
        OsHwDesc::DeviceTree(base, size) => (base, size),
        OsHwDesc::NotFound => (0, 0),
    };

    let (mut fs, password_opt) = redoxfs(os);

    print!("RedoxFS ");
    for i in 0..fs.header.uuid().len() {
        if i == 4 || i == 6 || i == 8 || i == 10 {
            print!("-");
        }

        print!("{:>02x}", fs.header.uuid()[i]);
    }
    println!(": {} MiB", fs.header.size() / MIBI as u64);
    println!();

    // Ferric Oxide: preset boot environment lines (QEMU's fw_cfg, with the fw_cfg_env
    // feature), read before the menu because they can choose the resolution and the kernel.
    let mut preset_storage = vec![0; PRESET_CAPACITY];
    let mut menu = Menu {
        live: cfg!(feature = "live"),
        edit_env: false,
        resolution: Resolution::Menu,
        trace_kernel: file_exists(&mut fs, Kernel::Trace.path()),
        preset: EnvBuf::new(&mut preset_storage),
    };
    #[cfg(all(feature = "fw_cfg_env", target_arch = "x86_64", target_os = "uefi"))]
    fw_cfg::load_preset(&mut menu.preset);
    menu.resolution = Resolution::from_env(menu.preset.as_bytes()).unwrap_or_else(|err| {
        log::warn!("{FERRIC_BOOT_RESOLUTION} ignored: {err}");
        Resolution::Menu
    });

    let mut mode_opts = Vec::new();
    for output_i in 0..os.video_outputs() {
        if output_i > 0 {
            os.clear_text();
        }
        mode_opts.push(select_mode(os, output_i, &mut menu));
    }

    let stack_size = 128 * KIBI;
    let stack_base = os.alloc_zeroed_page_aligned(stack_size);
    if stack_base.is_null() {
        panic!("Failed to allocate memory for stack");
    }

    let live_opt = if menu.live {
        let size = fs.header.size();

        print!("live: 0/{} MiB", size / MIBI as u64);

        let ptr = os.alloc_zeroed_page_aligned(size as usize);
        if ptr.is_null() {
            panic!("Failed to allocate memory for live");
        }

        let live = unsafe { slice::from_raw_parts_mut(ptr, size as usize) };

        let mut i = 0;
        for chunk in live.chunks_mut(MIBI) {
            print!("\rlive: {}/{} MiB", i / MIBI as u64, size / MIBI as u64);
            i += unsafe {
                fs.disk
                    .read_at(fs.block + i / redoxfs::BLOCK_SIZE, chunk)
                    .expect("Failed to read live disk") as u64
            };
        }
        println!("\rlive: {}/{} MiB", i / MIBI as u64, size / MIBI as u64);

        println!("Switching to live disk");
        unsafe {
            LIVE_OPT = Some((fs.block, slice::from_raw_parts_mut(ptr, size as usize)));
        }

        area_add(OsMemoryEntry {
            base: live.as_ptr() as u64,
            size: live.len() as u64,
            kind: OsMemoryKind::Reserved,
        });

        Some(live)
    } else {
        None
    };

    let max_env_size = 64 * KIBI;
    let env_base = os.alloc_zeroed_page_aligned(max_env_size);
    if env_base.is_null() {
        panic!("Failed to allocate memory for stack");
    }

    // Ferric Oxide: the environment is written, and edited, before the kernel is loaded,
    // because FERRIC_KERNEL in it chooses the kernel. Only the framebuffer keys, which need the
    // page tables, come after.
    let mut w = SliceWriter {
        slice: unsafe { slice::from_raw_parts_mut(env_base, max_env_size) },
        i: 0,
    };

    // Sample before the final UEFI memory-map snapshot; the counter-based
    // offset stays valid even if loading the kernel or the environment editor
    // delays kernel entry.
    #[cfg(target_arch = "aarch64")]
    if let Some(clock) = os.boot_time() {
        writeln!(w, "{}={clock}", ferric_boot_time::ENV_KEY)
            .expect("clock handoff fits the freshly allocated 64 KiB environment");
    }

    match hwdesc {
        OsHwDesc::Acpi(addr, size) => {
            writeln!(w, "RSDP_ADDR={addr:016x}").unwrap();
            writeln!(w, "RSDP_SIZE={size:016x}").unwrap();
        }
        #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
        OsHwDesc::DeviceTree(addr, size) => {
            writeln!(w, "DTB_ADDR={addr:016x}").unwrap();
            writeln!(w, "DTB_SIZE={size:016x}").unwrap();
        }
        OsHwDesc::NotFound => {}
    }

    if let Some(live) = live_opt {
        writeln!(w, "DISK_LIVE_ADDR={:016x}", live.as_ptr() as usize).unwrap();
        writeln!(w, "DISK_LIVE_SIZE={:016x}", live.len()).unwrap();
        writeln!(w, "REDOXFS_BLOCK={:016x}", 0).unwrap();
    } else {
        writeln!(w, "REDOXFS_BLOCK={:016x}", fs.block).unwrap();
    }
    write!(w, "REDOXFS_UUID=").unwrap();
    for i in 0..fs.header.uuid().len() {
        if i == 4 || i == 6 || i == 8 || i == 10 {
            write!(w, "-").unwrap();
        }

        write!(w, "{:>02x}", fs.header.uuid()[i]).unwrap();
    }
    writeln!(w).unwrap();
    if let Some(password) = password_opt {
        writeln!(
            w,
            "REDOXFS_PASSWORD_ADDR={:016x}",
            password.as_ptr() as usize
        )
        .unwrap();
        writeln!(w, "REDOXFS_PASSWORD_SIZE={:016x}", password.len()).unwrap();
    }

    #[cfg(target_arch = "riscv64")]
    {
        let boot_hartid = os::efi_get_boot_hartid()
            .expect("Could not retrieve boot hart id from EFI implementation!");
        writeln!(w, "BOOT_HART_ID={:016x}", boot_hartid).unwrap();
    }
    // Ferric Oxide: the preset lines go where the editor adds lines, so it shows them.
    w.write_bytes(menu.preset.as_bytes())
        .expect("a preset of at most a few KiB fits the freshly allocated 64 KiB environment");
    if menu.edit_env {
        editor::edit_env(os, env_base, &mut w.i, max_env_size);
    }
    let kernel_choice = selected_kernel(w.written(), menu.trace_kernel);

    let (kernel, kernel_entry) = {
        let kernel = load_to_memory(os, &mut fs, kernel_choice.path(), Filetype::Elf);
        let (kernel_entry, kernel_64bit) = elf_entry(kernel);
        unsafe {
            KERNEL_64BIT = kernel_64bit;
        }
        // Ferric Oxide: kernel image KASLR moves the entry point with the image.
        #[cfg(all(feature = "kaslr", any(target_arch = "x86", target_arch = "x86_64")))]
        let kernel_entry = kernel_entry + kaslr::randomize(kernel, kernel_64bit);
        (kernel, kernel_entry)
    };

    let (bootstrap_size, bootstrap_base) = {
        let initfs_slice = load_to_memory(os, &mut fs, "usr/lib/boot/initfs", Filetype::Initfs);

        let memory = unsafe {
            let total_size = initfs_slice.len().next_multiple_of(4096);
            let ptr = os.alloc_zeroed_page_aligned(total_size);
            assert!(!ptr.is_null(), "failed to allocate bootstrap+initfs memory");
            core::slice::from_raw_parts_mut(ptr, total_size)
        };
        memory[..initfs_slice.len()].copy_from_slice(initfs_slice);

        (memory.len() as u64, memory.as_mut_ptr() as u64)
    };

    // Select the final video modes before taking the UEFI memory-map snapshot
    // used to build the AArch64 page tables. SetMode may change the framebuffer
    // address and its cacheability descriptors.
    for (output_i, mode_opt) in mode_opts.iter_mut().enumerate() {
        if let Some(mode) = mode_opt {
            os.set_video_mode(output_i, mode);
        }
    }

    let page_phys = unsafe { paging_create(os, kernel.as_ptr() as u64, kernel.len() as u64) }
        .expect("Failed to set up paging");

    for output_i in 0..os.video_outputs() {
        if let Some(mode) = mode_opts[output_i] {
            if output_i == 0 {
                let virt = unsafe {
                    paging_framebuffer(
                        os,
                        page_phys,
                        mode.base,
                        (mode.stride * mode.height * 4) as u64,
                    )
                }
                .expect("Failed to map framebuffer");

                writeln!(w, "FRAMEBUFFER_ADDR={:016x}", mode.base).unwrap();
                writeln!(w, "FRAMEBUFFER_VIRT={virt:016x}").unwrap();
                writeln!(w, "FRAMEBUFFER_WIDTH={:016x}", mode.width).unwrap();
                writeln!(w, "FRAMEBUFFER_HEIGHT={:016x}", mode.height).unwrap();
                writeln!(w, "FRAMEBUFFER_STRIDE={:016x}", mode.stride).unwrap();
            } else {
                writeln!(
                    w,
                    "FRAMEBUFFER{}={:#x},{},{},{}",
                    output_i, mode.base, mode.width, mode.height, mode.stride,
                )
                .unwrap();
            }
        }
    }
    let env_size = w.i;
    // Ferric Oxide: bootstrap stops the boot on an environment this large; say why while the
    // console still shows it.
    if env_size >= boot_env::BOOTSTRAP_ENV_BYTES {
        log::warn!(
            "the boot environment has {env_size} bytes, bootstrap reads under {}: the boot will \
             stop there; shorten the preset or the edits",
            boot_env::BOOTSTRAP_ENV_BYTES
        );
    }

    #[allow(static_mut_refs)]
    (
        page_phys,
        kernel_entry,
        KernelArgs {
            kernel_base: kernel.as_ptr() as u64,
            kernel_size: kernel.len() as u64,
            stack_base: stack_base as u64,
            stack_size: stack_size as u64,
            env_base: env_base as u64,
            env_size: env_size as u64,
            acpi_rsdp_base,
            acpi_rsdp_size,
            areas_base: unsafe { AREAS.as_ptr() as u64 },
            areas_size: unsafe { (AREAS.len() * mem::size_of::<OsMemoryEntry>()) as u64 },
            bootstrap_base,
            bootstrap_size,
        },
    )
}
