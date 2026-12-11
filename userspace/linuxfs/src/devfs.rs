//! Clean-room `/dev` (`devfs`) virtual filesystem derived from `null(4)`,
//! `zero(4)`, `full(4)`, `random(4)`, `ptmx(4)`, and `tmpfs(5)`.
//!
//! Serves `/dev/{null,zero,full,random,urandom,tty,ptmx,pts/*,shm/*,fd,stdin,
//! stdout,stderr,dri,input}`. `/dev/shm` is an in-memory read-write temporary
//! store with POSIX permission and sticky-bit unlink enforcement.

use std::collections::{BTreeMap, VecDeque};
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ferric_linux_abi::drm_evdev::{evdev, ioc};
use syscall::data::{Stat, StatVfs};
use syscall::flag::{
    AT_REMOVEDIR, EVENT_READ, EVENT_WRITE, EventFlags, MapFlags, O_ACCMODE, O_APPEND, O_CREAT,
    O_DIRECTORY, O_EXCL, O_NOFOLLOW, O_RDONLY, O_STAT, O_SYMLINK, O_TRUNC, O_WRONLY,
};

use crate::vfs::{
    Caller, DirRecord, FsError, HandleId, HandleTable, NodeKind, VirtualFs,
    check_readonly_open_flags, join_relative_path, make_stat, normalize_scheme_path, read_slice_at,
    synthetic_inode,
};

const DEVFS_SALT: u64 = 0x4445_5646_5300_0003;
const SHM_PAGE_SIZE: usize = 4096;
const SHM_MAX_FILE_BYTES: usize = 64 * 1024 * 1024;
const SHM_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const EVDEV_MAX_QUEUE_LEN: usize = 256;

#[repr(C, align(4096))]
#[derive(Clone, Copy, Debug)]
struct AlignedPage([u8; SHM_PAGE_SIZE]);

impl Default for AlignedPage {
    fn default() -> Self {
        Self([0u8; SHM_PAGE_SIZE])
    }
}

/// Linux `CLOCK_REALTIME` ID accepted by `EVIOCSCLOCKID`.
pub const EVDEV_CLOCK_REALTIME: u32 = 0;
/// Linux `CLOCK_MONOTONIC` ID accepted by `EVIOCSCLOCKID`.
pub const EVDEV_CLOCK_MONOTONIC: u32 = 1;
/// Linux `CLOCK_BOOTTIME` ID accepted by `EVIOCSCLOCKID`.
pub const EVDEV_CLOCK_BOOTTIME: u32 = 7;

fn monotonic_process_epoch() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// Host/Redox backend supplying randomness, PTY enumeration, DRM card targets,
/// clock timestamps, and live native input events to [`DevFs`].
pub trait DevBackend {
    /// Fills `buf` with cryptographically strong random bytes (`/dev/random`,
    /// `/dev/urandom`).
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the underlying entropy source fails.
    fn fill_random(&mut self, buf: &mut [u8]) -> Result<usize, FsError>;

    /// Mixes caller-supplied entropy into the system CSPRNG (`/dev/random`,
    /// `/dev/urandom` root writes).
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the entropy sink rejects the write.
    fn write_random(&mut self, buf: &[u8]) -> Result<usize, FsError> {
        Ok(buf.len())
    }

    /// Lists active slave PTY entry names under `/dev/pts`.
    fn list_pts(&mut self) -> Vec<String>;

    /// Returns the ordered list of live DRM VT handle paths (for example
    /// `["/scheme/display.virtio-gpu/2", "/scheme/display.vesa/2"]`) exposed as
    /// `/dev/dri/card0`, `/dev/dri/card1`, ..., matching
    /// [`crate::enumerate_drm_cards`].
    fn drm_card_targets(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// Hook invoked when a non-`O_STAT` open targets `/dev/dri/card<card_index>`
    /// so the backend can activate the Linux seat VT when appropriate.
    fn on_drm_open(&mut self, _card_index: usize) {}

    /// Optional external event file descriptor (e.g. `/scheme/input/consumer`)
    /// to watch for `EVENT_READ` in the scheme event loop.
    fn external_event_fd(&mut self) -> Option<usize> {
        None
    }

    /// Drains any pending native input events (for example from
    /// `/scheme/input/consumer`) translated into Linux [`evdev::InputEvent`]
    /// batches grouped by target [`EvdevDevice`].
    fn drain_input_events(&mut self) -> Vec<(EvdevDevice, Vec<evdev::InputEvent>)> {
        Vec::new()
    }

    /// Returns `(tv_sec, tv_usec)` for a supported Linux evdev clock ID
    /// ([`EVDEV_CLOCK_REALTIME`], [`EVDEV_CLOCK_MONOTONIC`], or
    /// [`EVDEV_CLOCK_BOOTTIME`]).
    fn clock_time(&self, clock_id: u32) -> (i64, i64) {
        match clock_id {
            EVDEV_CLOCK_REALTIME => {
                let d = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default();
                (d.as_secs() as i64, i64::from(d.subsec_micros()))
            }
            _ => {
                let d = monotonic_process_epoch().elapsed();
                (d.as_secs() as i64, i64::from(d.subsec_micros()))
            }
        }
    }
}

/// Deterministic [`DevBackend`] for host unit tests and examples.
#[derive(Clone, Debug)]
pub struct MockDevBackend {
    counter: u8,
    /// Synthetic PTY slave names listed in `/dev/pts`.
    pub pts_entries: Vec<String>,
    /// Synthetic DRM target paths exposed at `/dev/dri/card0..N`.
    pub drm_targets: Vec<String>,
    /// Queued synthetic native input batches returned by `drain_input_events`.
    pub pending_inputs: Vec<(EvdevDevice, Vec<evdev::InputEvent>)>,
    /// Synthetic `(tv_sec, tv_usec)` returned for `CLOCK_REALTIME`.
    pub realtime_clock: (i64, i64),
    /// Synthetic `(tv_sec, tv_usec)` returned for `CLOCK_MONOTONIC` / `CLOCK_BOOTTIME`.
    pub monotonic_clock: (i64, i64),
    /// Records card indices opened via `on_drm_open`.
    pub opened_drm_cards: Vec<usize>,
    /// Records entropy bytes written through `write_random`.
    pub written_entropy: Vec<u8>,
}

impl Default for MockDevBackend {
    fn default() -> Self {
        Self {
            counter: 0x42,
            pts_entries: vec![String::from("0"), String::from("1")],
            drm_targets: vec![String::from("/scheme/display.virtio-gpu/7/0")],
            pending_inputs: Vec::new(),
            realtime_clock: (1_700_000_000, 123_456),
            monotonic_clock: (42, 654_321),
            opened_drm_cards: Vec::new(),
            written_entropy: Vec::new(),
        }
    }
}

impl DevBackend for MockDevBackend {
    fn fill_random(&mut self, buf: &mut [u8]) -> Result<usize, FsError> {
        for slot in buf.iter_mut() {
            *slot = self.counter;
            self.counter = self.counter.wrapping_add(17);
        }
        Ok(buf.len())
    }

    fn write_random(&mut self, buf: &[u8]) -> Result<usize, FsError> {
        self.written_entropy.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn list_pts(&mut self) -> Vec<String> {
        self.pts_entries.clone()
    }

    fn drm_card_targets(&mut self) -> Vec<String> {
        self.drm_targets.clone()
    }

    fn on_drm_open(&mut self, card_index: usize) {
        self.opened_drm_cards.push(card_index);
    }

    fn drain_input_events(&mut self) -> Vec<(EvdevDevice, Vec<evdev::InputEvent>)> {
        std::mem::take(&mut self.pending_inputs)
    }

    fn clock_time(&self, clock_id: u32) -> (i64, i64) {
        match clock_id {
            EVDEV_CLOCK_REALTIME => self.realtime_clock,
            _ => self.monotonic_clock,
        }
    }
}

#[derive(Debug)]
struct ShmInode {
    uid: u32,
    gid: u32,
    perm: u16,
    pages: Vec<AlignedPage>,
    page_map_counts: Vec<usize>,
    len: usize,
    open_handles: usize,
    unlinked: bool,
}

impl ShmInode {
    fn allocated_bytes(&self) -> usize {
        self.pages.len().saturating_mul(SHM_PAGE_SIZE)
    }

    fn has_active_maps(&self) -> bool {
        self.page_map_counts.iter().any(|&c| c > 0)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> usize {
        let Ok(start) = usize::try_from(offset) else {
            return 0;
        };
        if start >= self.len || buf.is_empty() {
            return 0;
        }
        let avail = self.len.saturating_sub(start).min(buf.len());
        let mut done = 0usize;
        while done < avail {
            let pos = start.saturating_add(done);
            let page_idx = pos / SHM_PAGE_SIZE;
            let page_off = pos % SHM_PAGE_SIZE;
            let chunk = SHM_PAGE_SIZE
                .saturating_sub(page_off)
                .min(avail.saturating_sub(done));
            let Some(page) = self.pages.get(page_idx) else {
                break;
            };
            buf[done..done + chunk].copy_from_slice(&page.0[page_off..page_off + chunk]);
            done = done.saturating_add(chunk);
        }
        done
    }

    fn write_bytes_in_bounds(&mut self, start: usize, buf: &[u8]) {
        let mut done = 0usize;
        while done < buf.len() {
            let pos = start.saturating_add(done);
            let page_idx = pos / SHM_PAGE_SIZE;
            let page_off = pos % SHM_PAGE_SIZE;
            let chunk = SHM_PAGE_SIZE
                .saturating_sub(page_off)
                .min(buf.len().saturating_sub(done));
            if let Some(page) = self.pages.get_mut(page_idx) {
                page.0[page_off..page_off + chunk].copy_from_slice(&buf[done..done + chunk]);
            }
            done = done.saturating_add(chunk);
        }
    }

    fn zero_range(&mut self, start: usize, end: usize) {
        let mut pos = start;
        while pos < end {
            let page_idx = pos / SHM_PAGE_SIZE;
            let page_off = pos % SHM_PAGE_SIZE;
            let chunk = SHM_PAGE_SIZE
                .saturating_sub(page_off)
                .min(end.saturating_sub(pos));
            if let Some(page) = self.pages.get_mut(page_idx) {
                page.0[page_off..page_off + chunk].fill(0);
            }
            pos = pos.saturating_add(chunk);
        }
    }
}

/// Virtual Linux evdev input device served under `/dev/input/event*`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvdevDevice {
    /// Virtual keyboard device (`/dev/input/event0`, major 13, minor 64).
    Keyboard,
    /// Virtual pointer device (`/dev/input/event1`, major 13, minor 65).
    Pointer,
}

/// Stateful translator converting 24-byte Redox `orbclient::Event` packets
/// read from `/scheme/input/consumer` into Linux [`evdev::InputEvent`] batches.
#[derive(Clone, Copy, Debug, Default)]
pub struct OrbInputTranslator {
    button_mask: u8,
}

impl OrbInputTranslator {
    /// Size of one raw `orbclient::Event` record (`code: i64, a: i64, b: i64`).
    pub const ORB_EVENT_SIZE: usize = 24;

    /// Translates one raw 24-byte `orbclient::Event` into zero or more Linux
    /// evdev events for either [`EvdevDevice::Keyboard`] or
    /// [`EvdevDevice::Pointer`].
    #[must_use]
    pub fn translate_bytes(
        &mut self,
        raw: &[u8; Self::ORB_EVENT_SIZE],
    ) -> Option<(EvdevDevice, Vec<evdev::InputEvent>)> {
        let code = i64::from_ne_bytes(raw[0..8].try_into().ok()?);
        let a = i64::from_ne_bytes(raw[8..16].try_into().ok()?);
        let b = i64::from_ne_bytes(raw[16..24].try_into().ok()?);
        self.translate(code, a, b)
    }

    /// Translates decoded `(code, a, b)` fields of an `orbclient::Event`.
    #[must_use]
    pub fn translate(
        &mut self,
        code: i64,
        a: i64,
        b: i64,
    ) -> Option<(EvdevDevice, Vec<evdev::InputEvent>)> {
        const ORB_EVENT_KEY: i64 = 1;
        const ORB_EVENT_MOUSE: i64 = 2;
        const ORB_EVENT_BUTTON: i64 = 3;
        const ORB_EVENT_SCROLL: i64 = 4;
        const ORB_EVENT_MOUSE_RELATIVE: i64 = 11;

        let syn = evdev::InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            type_: evdev::EV_SYN,
            code: evdev::SYN_REPORT,
            value: 0,
        };

        match code {
            ORB_EVENT_KEY => {
                let scancode = (b & 0xff) as u8;
                let pressed = (b & 0x100) != 0;
                let linux_key = map_orb_scancode_to_linux_key(scancode)?;
                Some((
                    EvdevDevice::Keyboard,
                    vec![
                        evdev::InputEvent {
                            tv_sec: 0,
                            tv_usec: 0,
                            type_: evdev::EV_KEY,
                            code: linux_key,
                            value: i32::from(pressed),
                        },
                        syn,
                    ],
                ))
            }
            ORB_EVENT_MOUSE => {
                let x = a as i32;
                let y = b as i32;
                Some((
                    EvdevDevice::Pointer,
                    vec![
                        evdev::InputEvent {
                            tv_sec: 0,
                            tv_usec: 0,
                            type_: evdev::EV_ABS,
                            code: evdev::ABS_X,
                            value: x,
                        },
                        evdev::InputEvent {
                            tv_sec: 0,
                            tv_usec: 0,
                            type_: evdev::EV_ABS,
                            code: evdev::ABS_Y,
                            value: y,
                        },
                        syn,
                    ],
                ))
            }
            ORB_EVENT_MOUSE_RELATIVE => {
                let dx = a as i32;
                let dy = b as i32;
                if dx == 0 && dy == 0 {
                    return None;
                }
                let mut evs = Vec::with_capacity(3);
                if dx != 0 {
                    evs.push(evdev::InputEvent {
                        tv_sec: 0,
                        tv_usec: 0,
                        type_: evdev::EV_REL,
                        code: evdev::REL_X,
                        value: dx,
                    });
                }
                if dy != 0 {
                    evs.push(evdev::InputEvent {
                        tv_sec: 0,
                        tv_usec: 0,
                        type_: evdev::EV_REL,
                        code: evdev::REL_Y,
                        value: dy,
                    });
                }
                evs.push(syn);
                Some((EvdevDevice::Pointer, evs))
            }
            ORB_EVENT_BUTTON => {
                let next_mask = (a & 0x07) as u8;
                let diff = self.button_mask ^ next_mask;
                self.button_mask = next_mask;
                if diff == 0 {
                    return None;
                }
                let mut evs = Vec::with_capacity(4);
                for (bit, btn) in [
                    (0x01u8, evdev::BTN_LEFT),
                    (0x02u8, evdev::BTN_MIDDLE),
                    (0x04u8, evdev::BTN_RIGHT),
                ] {
                    if (diff & bit) != 0 {
                        evs.push(evdev::InputEvent {
                            tv_sec: 0,
                            tv_usec: 0,
                            type_: evdev::EV_KEY,
                            code: btn,
                            value: i32::from((next_mask & bit) != 0),
                        });
                    }
                }
                evs.push(syn);
                Some((EvdevDevice::Pointer, evs))
            }
            ORB_EVENT_SCROLL => {
                let sx = a as i32;
                let sy = b as i32;
                if sx == 0 && sy == 0 {
                    return None;
                }
                let mut evs = Vec::with_capacity(3);
                if sy != 0 {
                    evs.push(evdev::InputEvent {
                        tv_sec: 0,
                        tv_usec: 0,
                        type_: evdev::EV_REL,
                        code: evdev::REL_WHEEL,
                        value: sy,
                    });
                }
                if sx != 0 {
                    evs.push(evdev::InputEvent {
                        tv_sec: 0,
                        tv_usec: 0,
                        type_: evdev::EV_REL,
                        code: evdev::REL_HWHEEL,
                        value: sx,
                    });
                }
                evs.push(syn);
                Some((EvdevDevice::Pointer, evs))
            }
            _ => None,
        }
    }
}

/// Maps a Redox `orbclient` key identifier (`K_*` from `orbclient::event`) to
/// the corresponding Linux `input-event-codes.h` `KEY_*` code.
///
/// Orbclient uses XT Set 1 numbers for the main typing block (`0x01..=0x46`
/// except `K_PRTSC = 0x37`), reuses `0x47..=0x53` exclusively for navigation
/// keys (`K_HOME`, `K_UP`, `K_PGUP`, `K_LEFT`, `K_RIGHT`, `K_END`, `K_DOWN`,
/// `K_PGDN`, `K_INS`, `K_DEL`), places numpad keys in `0x70..=0x7F`, and
/// places media keys at `0x80+`.
#[must_use]
pub fn map_orb_scancode_to_linux_key(scancode: u8) -> Option<u16> {
    match scancode {
        // Print Screen (`K_PRTSC = 0x37` -> `KEY_SYSRQ = 99`).
        0x37 => Some(99),
        // Main alphanumeric, modifier, and F1..F10 block (1:1 with Linux KEY_*).
        0x01..=0x36 | 0x38..=0x46 => Some(u16::from(scancode)),
        // Navigation cluster (`0x47..=0x53` in Orbclient are navigation keys, not KP).
        0x47 => Some(102), // KEY_HOME
        0x48 => Some(103), // KEY_UP
        0x49 => Some(104), // KEY_PAGEUP
        0x4B => Some(105), // KEY_LEFT
        0x4D => Some(106), // KEY_RIGHT
        0x4F => Some(107), // KEY_END
        0x50 => Some(108), // KEY_DOWN
        0x51 => Some(109), // KEY_PAGEDOWN
        0x52 => Some(110), // KEY_INSERT
        0x53 => Some(111), // KEY_DELETE
        // ISO/UK 102nd key (`0x56` -> `KEY_102ND = 86`), F11, F12.
        0x56 => Some(86), // KEY_102ND
        0x57 => Some(87), // KEY_F11
        0x58 => Some(88), // KEY_F12
        // System / Super / Menu keys.
        0x5B => Some(125), // KEY_LEFTMETA
        0x5C => Some(126), // KEY_RIGHTMETA
        0x5D => Some(127), // KEY_COMPOSE
        0x5E => Some(116), // KEY_POWER
        0x5F => Some(142), // KEY_SLEEP
        // Right Ctrl / AltGr (`K_RIGHT_CTRL` / `K_ALT_GR = 0x64`).
        0x64 => Some(97), // KEY_RIGHTCTRL
        // Numpad cluster (`0x70..=0x7F` in Orbclient).
        0x70 => Some(82), // KEY_KP0
        0x71 => Some(79), // KEY_KP1
        0x72 => Some(80), // KEY_KP2
        0x73 => Some(81), // KEY_KP3
        0x74 => Some(75), // KEY_KP4
        0x75 => Some(76), // KEY_KP5
        0x76 => Some(77), // KEY_KP6
        0x77 => Some(71), // KEY_KP7
        0x78 => Some(72), // KEY_KP8
        0x79 => Some(73), // KEY_KP9
        0x7A => Some(83), // KEY_KPDOT
        0x7B => Some(74), // KEY_KPMINUS
        0x7C => Some(78), // KEY_KPPLUS
        0x7D => Some(55), // KEY_KPASTERISK
        0x7E => Some(98), // KEY_KPSLASH
        0x7F => Some(96), // KEY_KPENTER
        // Media keys (`0x80 + scancode` in Orbclient).
        0x90 => Some(165), // KEY_PREVIOUSSONG (K_MEDIA_REWIND)
        0x99 => Some(163), // KEY_NEXTSONG (K_MEDIA_FAST_FORWARD)
        0xA0 => Some(113), // KEY_MUTE (K_VOLUME_TOGGLE)
        0xA2 => Some(164), // KEY_PLAYPAUSE (K_MEDIA_PLAY_PAUSE)
        0xA4 => Some(166), // KEY_STOPCD (K_MEDIA_STOP)
        0xAE => Some(114), // KEY_VOLUMEDOWN (K_VOLUME_DOWN)
        0xB0 => Some(115), // KEY_VOLUMEUP (K_VOLUME_UP)
        _ => None,
    }
}

impl EvdevDevice {
    const fn minor(self) -> u64 {
        match self {
            Self::Keyboard => evdev::EVDEV_MINOR_BASE,
            Self::Pointer => evdev::EVDEV_MINOR_BASE + 1,
        }
    }

    const fn name(self) -> &'static [u8] {
        match self {
            Self::Keyboard => b"Ferric Virtual Keyboard\0",
            Self::Pointer => b"Ferric Virtual Pointer\0",
        }
    }

    const fn phys(self) -> &'static [u8] {
        match self {
            Self::Keyboard => b"ferric/input0\0",
            Self::Pointer => b"ferric/input1\0",
        }
    }

    const fn product_id(self) -> u16 {
        match self {
            Self::Keyboard => 0x0001,
            Self::Pointer => 0x0002,
        }
    }
}

#[derive(Clone, Debug)]
enum DevHandleKind {
    Directory(Vec<DirRecord>),
    Symlink(String),
    Null,
    Zero,
    Full,
    Random,
    Evdev {
        device: EvdevDevice,
        readable: bool,
        writable: bool,
        grabbed: bool,
        clock_id: u32,
        queue: VecDeque<evdev::InputEvent>,
    },
    ShmFile {
        inode_id: u64,
        readable: bool,
        writable: bool,
    },
}

#[derive(Clone, Debug)]
struct DevHandle {
    path: String,
    kind: DevHandleKind,
    uid: u32,
    gid: u32,
    perm: u16,
}

/// Maximum normalized absolute pointer coordinate emitted by Redox input
/// drivers (`ps2d` vmmouse and `usbhidd` both scale to `0..=65535`).
const EVDEV_ABS_MAX: i32 = 65_535;

/// Virtual `/dev` filesystem served by `devfsd`.
pub struct DevFs<B: DevBackend> {
    backend: B,
    handles: HandleTable<DevHandle>,
    shm_names: BTreeMap<String, u64>,
    shm_inodes: BTreeMap<u64, ShmInode>,
    next_shm_inode: u64,
    shm_allocated_bytes: usize,
    shm_total_cap: usize,
    readable_notifications: Vec<HandleId>,
    last_abs_x: i32,
    last_abs_y: i32,
}

impl<B: DevBackend> DevFs<B> {
    /// Creates a new [`DevFs`] backed by `backend`.
    #[must_use]
    pub fn new(backend: B) -> Self {
        Self::with_shm_quota(backend, SHM_MAX_TOTAL_BYTES)
    }

    /// Creates a new [`DevFs`] with an explicit total `/dev/shm` byte quota.
    #[must_use]
    pub fn with_shm_quota(backend: B, shm_total_cap: usize) -> Self {
        Self {
            backend,
            handles: HandleTable::new(),
            shm_names: BTreeMap::new(),
            shm_inodes: BTreeMap::new(),
            next_shm_inode: 1,
            shm_allocated_bytes: 0,
            shm_total_cap,
            readable_notifications: Vec::new(),
            last_abs_x: 0,
            last_abs_y: 0,
        }
    }

    fn reclaim_shm_if_unused(&mut self, inode_id: u64) {
        let should_drop = self.shm_inodes.get(&inode_id).is_some_and(|inode| {
            inode.unlinked && inode.open_handles == 0 && !inode.has_active_maps()
        });
        if should_drop && let Some(removed) = self.shm_inodes.remove(&inode_id) {
            self.shm_allocated_bytes = self
                .shm_allocated_bytes
                .saturating_sub(removed.allocated_bytes());
        }
    }

    fn trim_unmapped_shm_pages(&mut self, inode_id: u64) {
        let Some(inode) = self.shm_inodes.get_mut(&inode_id) else {
            return;
        };
        if inode.has_active_maps() {
            return;
        }
        let needed_pages = inode.len.div_ceil(SHM_PAGE_SIZE);
        if needed_pages < inode.pages.len() {
            let old_bytes = inode.allocated_bytes();
            inode.pages.truncate(needed_pages);
            inode.page_map_counts.truncate(needed_pages);
            let new_bytes = inode.allocated_bytes();
            self.shm_allocated_bytes = self
                .shm_allocated_bytes
                .saturating_sub(old_bytes.saturating_sub(new_bytes));
            let tail_end = needed_pages.saturating_mul(SHM_PAGE_SIZE);
            if inode.len < tail_end {
                inode.zero_range(inode.len, tail_end);
            }
        }
    }

    fn ensure_shm_pages(&mut self, inode_id: u64, needed_pages: usize) -> Result<(), FsError> {
        let needed_bytes = needed_pages
            .checked_mul(SHM_PAGE_SIZE)
            .ok_or(FsError::NoSpace)?;
        if needed_bytes > SHM_MAX_FILE_BYTES {
            return Err(FsError::NoSpace);
        }
        let Some(inode) = self.shm_inodes.get(&inode_id) else {
            return Err(FsError::NotFound);
        };
        let cur_pages = inode.pages.len();
        if needed_pages <= cur_pages {
            return Ok(());
        }
        if inode.has_active_maps() {
            return Err(FsError::Busy);
        }
        let delta_bytes = needed_pages
            .saturating_sub(cur_pages)
            .saturating_mul(SHM_PAGE_SIZE);
        let next_total = self
            .shm_allocated_bytes
            .checked_add(delta_bytes)
            .ok_or(FsError::NoSpace)?;
        if next_total > self.shm_total_cap {
            return Err(FsError::NoSpace);
        }
        let inode = self
            .shm_inodes
            .get_mut(&inode_id)
            .ok_or(FsError::NotFound)?;
        inode.pages.resize(needed_pages, AlignedPage::default());
        inode.page_map_counts.resize(needed_pages, 0);
        self.shm_allocated_bytes = next_total;
        Ok(())
    }

    fn resize_shm_inode(&mut self, inode_id: u64, new_len: usize) -> Result<(), FsError> {
        if new_len > SHM_MAX_FILE_BYTES {
            return Err(FsError::NoSpace);
        }
        let needed_pages = new_len.div_ceil(SHM_PAGE_SIZE);
        self.ensure_shm_pages(inode_id, needed_pages)?;
        let inode = self
            .shm_inodes
            .get_mut(&inode_id)
            .ok_or(FsError::NotFound)?;
        let old_len = inode.len;
        if new_len < old_len {
            if inode.has_active_maps() {
                // Keep backing pages pinned at their existing addresses while mapped;
                // `munmap` trims and refunds excess pages once the last mapping ends.
                inode.zero_range(new_len, old_len);
            } else {
                let old_bytes = inode.allocated_bytes();
                inode.pages.truncate(needed_pages);
                inode.page_map_counts.truncate(needed_pages);
                let new_bytes = inode.allocated_bytes();
                self.shm_allocated_bytes = self
                    .shm_allocated_bytes
                    .saturating_sub(old_bytes.saturating_sub(new_bytes));
                let tail_end = needed_pages.saturating_mul(SHM_PAGE_SIZE);
                if new_len < tail_end {
                    inode.zero_range(new_len, tail_end);
                }
            }
        }
        inode.len = new_len;
        Ok(())
    }

    fn insert_handle(
        &mut self,
        path: String,
        kind: DevHandleKind,
        uid: u32,
        gid: u32,
        perm: u16,
    ) -> HandleId {
        self.handles.insert(DevHandle {
            path,
            kind,
            uid,
            gid,
            perm,
        })
    }

    fn open_char_device(
        &mut self,
        path: &str,
        raw_path: &str,
        flags: usize,
        dev: DevHandleKind,
    ) -> Result<HandleId, FsError> {
        let is_stat = (flags & O_STAT) != 0;
        let wants_dir = (flags & O_DIRECTORY) != 0 || raw_path.ends_with('/');
        if wants_dir {
            return Err(FsError::NotDirectory);
        }
        if !is_stat && (flags & (O_CREAT | O_EXCL)) == (O_CREAT | O_EXCL) {
            return Err(FsError::AlreadyExists);
        }
        Ok(self.insert_handle(path.to_owned(), dev, 0, 0, 0o666))
    }

    fn open_symlink(
        &mut self,
        path: &str,
        target: String,
        flags: usize,
        raw_path: &str,
    ) -> Result<HandleId, FsError> {
        check_readonly_open_flags(NodeKind::Symlink, flags, raw_path)?;
        Ok(self.insert_handle(path.to_owned(), DevHandleKind::Symlink(target), 0, 0, 0o777))
    }

    fn reopen_shm_inode(
        &mut self,
        inode_id: u64,
        path: String,
        flags: usize,
        caller: Caller,
    ) -> Result<HandleId, FsError> {
        let is_stat = (flags & O_STAT) != 0;
        let wants_dir = (flags & O_DIRECTORY) != 0;
        if wants_dir {
            return Err(FsError::NotDirectory);
        }
        let accmode = flags & O_ACCMODE;
        let readable =
            !is_stat && (accmode == O_RDONLY || accmode == (O_RDONLY | O_WRONLY) || accmode == 0);
        let writable = !is_stat && (accmode == O_WRONLY || accmode == (O_RDONLY | O_WRONLY));
        let trunc = (flags & O_TRUNC) != 0;

        let (uid, gid, perm) = {
            let existing = self.shm_inodes.get(&inode_id).ok_or(FsError::NotFound)?;
            if !is_stat {
                check_perm(
                    existing.uid,
                    existing.gid,
                    existing.perm,
                    caller,
                    readable,
                    writable,
                )?;
            }
            (existing.uid, existing.gid, existing.perm)
        };
        if !is_stat && trunc && writable {
            self.resize_shm_inode(inode_id, 0)?;
        }
        if let Some(existing) = self.shm_inodes.get_mut(&inode_id) {
            existing.open_handles = existing.open_handles.saturating_add(1);
        }
        Ok(self.insert_handle(
            path,
            DevHandleKind::ShmFile {
                inode_id,
                readable,
                writable,
            },
            uid,
            gid,
            perm,
        ))
    }

    fn open_shm_file(
        &mut self,
        name: &str,
        flags: usize,
        raw_path: &str,
        caller: Caller,
    ) -> Result<HandleId, FsError> {
        if name.is_empty() || name.contains('/') {
            return Err(FsError::NotFound);
        }
        let is_stat = (flags & O_STAT) != 0;
        let wants_dir = (flags & O_DIRECTORY) != 0 || raw_path.ends_with('/');
        if wants_dir {
            return Err(FsError::NotDirectory);
        }
        let accmode = flags & O_ACCMODE;
        let readable =
            !is_stat && (accmode == O_RDONLY || accmode == (O_RDONLY | O_WRONLY) || accmode == 0);
        let writable = !is_stat && (accmode == O_WRONLY || accmode == (O_RDONLY | O_WRONLY));
        let create = (flags & O_CREAT) != 0;
        let excl = (flags & O_EXCL) != 0;

        if let Some(&inode_id) = self.shm_names.get(name) {
            if create && excl {
                return Err(FsError::AlreadyExists);
            }
            return self.reopen_shm_inode(inode_id, format!("/shm/{name}"), flags, caller);
        }

        if !create {
            return Err(FsError::NotFound);
        }
        let mode = ((flags & 0o777) as u16).max(0o600);
        let inode_id = self.next_shm_inode;
        self.next_shm_inode = self.next_shm_inode.saturating_add(1);
        self.shm_names.insert(name.to_owned(), inode_id);
        self.shm_inodes.insert(
            inode_id,
            ShmInode {
                uid: caller.uid,
                gid: caller.gid,
                perm: mode,
                pages: Vec::new(),
                page_map_counts: Vec::new(),
                len: 0,
                open_handles: 1,
                unlinked: false,
            },
        );
        Ok(self.insert_handle(
            format!("/shm/{name}"),
            DevHandleKind::ShmFile {
                inode_id,
                readable,
                writable,
            },
            caller.uid,
            caller.gid,
            mode,
        ))
    }

    fn open_evdev(
        &mut self,
        norm_path: &str,
        raw_path: &str,
        flags: usize,
        device: EvdevDevice,
        caller: Caller,
    ) -> Result<HandleId, FsError> {
        if raw_path.ends_with('/') {
            return Err(FsError::NotDirectory);
        }
        if (flags & O_DIRECTORY) != 0 && (flags & O_STAT) == 0 {
            return Err(FsError::NotDirectory);
        }
        if (flags & (O_CREAT | O_EXCL)) == (O_CREAT | O_EXCL) {
            return Err(FsError::AlreadyExists);
        }
        let acc = flags & O_ACCMODE;
        let is_stat = (flags & O_STAT) != 0;
        let readable = !is_stat && (acc == 0 || acc == O_RDONLY || acc == (O_RDONLY | O_WRONLY));
        let writable = !is_stat && (acc == O_WRONLY || acc == (O_RDONLY | O_WRONLY));
        // Restrict live evdev input streams to privileged seat owners (`uid == 0`)
        // so unrelated unprivileged processes cannot eavesdrop on physical
        // keystrokes or inject synthetic events. `O_STAT` remains allowed.
        if (readable || writable) && caller.uid != 0 {
            return Err(FsError::PermissionDenied);
        }
        Ok(self.insert_handle(
            norm_path.to_owned(),
            DevHandleKind::Evdev {
                device,
                readable,
                writable,
                grabbed: false,
                clock_id: 1, // CLOCK_MONOTONIC
                queue: VecDeque::new(),
            },
            0,
            0,
            0o600,
        ))
    }

    fn push_evdev_events(&mut self, device: EvdevDevice, events: &[evdev::InputEvent]) {
        if events.is_empty() {
            return;
        }
        if device == EvdevDevice::Pointer {
            for ev in events {
                if ev.type_ == evdev::EV_ABS {
                    if ev.code == evdev::ABS_X {
                        self.last_abs_x = ev.value.clamp(0, EVDEV_ABS_MAX);
                    } else if ev.code == evdev::ABS_Y {
                        self.last_abs_y = ev.value.clamp(0, EVDEV_ABS_MAX);
                    }
                }
            }
        }
        let has_grabber = self.handles.values_mut().any(|h| {
            matches!(
                h.kind,
                DevHandleKind::Evdev {
                    device: h_dev,
                    grabbed: true,
                    ..
                } if h_dev == device
            )
        });
        let backend = &self.backend;
        for (&id, handle) in self.handles.iter_mut() {
            if let DevHandleKind::Evdev {
                device: h_dev,
                readable,
                grabbed,
                clock_id,
                ref mut queue,
                ..
            } = handle.kind
                && h_dev == device
                && readable
                && (!has_grabber || grabbed)
            {
                let (tv_sec, tv_usec) = backend.clock_time(clock_id);
                for &ev in events {
                    if queue.len() >= EVDEV_MAX_QUEUE_LEN {
                        let _ = queue.pop_front();
                    }
                    let stamped = evdev::InputEvent {
                        tv_sec,
                        tv_usec,
                        ..ev
                    };
                    queue.push_back(stamped);
                }
                if !self.readable_notifications.contains(&id) {
                    self.readable_notifications.push(id);
                }
            }
        }
    }
}

impl<B: DevBackend> VirtualFs for DevFs<B> {
    fn scheme_name(&self) -> &str {
        "dev"
    }

    fn open_root(&mut self) -> Result<HandleId, FsError> {
        self.open("/", 0, Caller::root())
    }

    fn open(&mut self, path: &str, flags: usize, caller: Caller) -> Result<HandleId, FsError> {
        let norm = normalize_scheme_path(path)?;
        if norm == "/" {
            check_readonly_open_flags(NodeKind::Directory, flags, path)?;
            let entries = vec![
                dir_rec("/dri", "dri", NodeKind::Directory),
                dir_rec("/fd", "fd", NodeKind::Symlink),
                dir_rec("/full", "full", NodeKind::CharDevice),
                dir_rec("/input", "input", NodeKind::Directory),
                dir_rec("/null", "null", NodeKind::CharDevice),
                dir_rec("/ptmx", "ptmx", NodeKind::Symlink),
                dir_rec("/pts", "pts", NodeKind::Directory),
                dir_rec("/random", "random", NodeKind::CharDevice),
                dir_rec("/shm", "shm", NodeKind::Directory),
                dir_rec("/stderr", "stderr", NodeKind::Symlink),
                dir_rec("/stdin", "stdin", NodeKind::Symlink),
                dir_rec("/stdout", "stdout", NodeKind::Symlink),
                dir_rec("/tty", "tty", NodeKind::Symlink),
                dir_rec("/urandom", "urandom", NodeKind::CharDevice),
                dir_rec("/zero", "zero", NodeKind::CharDevice),
            ];
            return Ok(self.insert_handle(
                String::from("/"),
                DevHandleKind::Directory(entries),
                0,
                0,
                0o755,
            ));
        }

        let segs: Vec<&str> = norm.trim_start_matches('/').split('/').collect();
        match segs.as_slice() {
            ["null"] => self.open_char_device("/null", path, flags, DevHandleKind::Null),
            ["zero"] => self.open_char_device("/zero", path, flags, DevHandleKind::Zero),
            ["full"] => self.open_char_device("/full", path, flags, DevHandleKind::Full),
            ["random"] | ["urandom"] => {
                let acc = flags & O_ACCMODE;
                let wants_write =
                    (flags & O_STAT) == 0 && (acc == O_WRONLY || acc == (O_RDONLY | O_WRONLY));
                if wants_write && caller.uid != 0 {
                    return Err(FsError::NotPermitted);
                }
                self.open_char_device(&norm, path, flags, DevHandleKind::Random)
            }
            ["tty"] => self.open_symlink("/tty", String::from("/scheme/libc/tty"), flags, path),
            ["ptmx"] => self.open_symlink("/ptmx", String::from("/scheme/pty/ptmx"), flags, path),
            ["fd"] => self.open_symlink("/fd", String::from("/proc/self/fd"), flags, path),
            ["fd", rest @ ..] => {
                // Redirect `/dev/fd/<n>` across schemes to `/proc/self/fd/<n>`.
                let target = format!("/proc/self/fd/{}", rest.join("/"));
                self.open_symlink(&norm, target, flags, path)
            }
            ["stdin"] => self.open_symlink("/stdin", String::from("/proc/self/fd/0"), flags, path),
            ["stdout"] => {
                self.open_symlink("/stdout", String::from("/proc/self/fd/1"), flags, path)
            }
            ["stderr"] => {
                self.open_symlink("/stderr", String::from("/proc/self/fd/2"), flags, path)
            }
            ["pts"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                let entries = self
                    .backend
                    .list_pts()
                    .into_iter()
                    .map(|name| dir_rec(&format!("/pts/{name}"), &name, NodeKind::Symlink))
                    .collect();
                Ok(self.insert_handle(
                    String::from("/pts"),
                    DevHandleKind::Directory(entries),
                    0,
                    0,
                    0o755,
                ))
            }
            ["pts", name] => {
                let target = format!("/scheme/pty/{name}");
                self.open_symlink(&format!("/pts/{name}"), target, flags, path)
            }
            ["shm"] => {
                if (flags & O_NOFOLLOW) != 0 && (flags & O_SYMLINK) != 0 {
                    // Opening a directory with O_SYMLINK still yields the directory.
                }
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                let entries = self
                    .shm_names
                    .iter()
                    .map(|(name, &inode_id)| DirRecord {
                        ino: shm_inode_number(inode_id),
                        name: name.clone(),
                        kind: NodeKind::Regular,
                    })
                    .collect();
                Ok(self.insert_handle(
                    String::from("/shm"),
                    DevHandleKind::Directory(entries),
                    0,
                    0,
                    0o1777,
                ))
            }
            ["shm", name] => self.open_shm_file(name, flags, path, caller),
            ["dri"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                let targets = self.backend.drm_card_targets();
                let entries = (0..targets.len())
                    .map(|idx| {
                        let name = format!("card{idx}");
                        dir_rec(&format!("/dri/{name}"), &name, NodeKind::Symlink)
                    })
                    .collect();
                Ok(self.insert_handle(
                    String::from("/dri"),
                    DevHandleKind::Directory(entries),
                    0,
                    0,
                    0o755,
                ))
            }
            ["dri", card_name] => {
                let idx = card_name
                    .strip_prefix("card")
                    .and_then(|s| s.parse::<usize>().ok())
                    .ok_or(FsError::NotFound)?;
                let targets = self.backend.drm_card_targets();
                let target = targets.get(idx).cloned().ok_or(FsError::NotFound)?;
                if flags & (O_STAT | O_NOFOLLOW | O_SYMLINK) == 0 {
                    self.backend.on_drm_open(idx);
                }
                self.open_symlink(&format!("/dri/{card_name}"), target, flags, path)
            }
            ["input"] => {
                check_readonly_open_flags(NodeKind::Directory, flags, path)?;
                let entries = vec![
                    dir_rec("/input/event0", "event0", NodeKind::CharDevice),
                    dir_rec("/input/event1", "event1", NodeKind::CharDevice),
                ];
                Ok(self.insert_handle(
                    String::from("/input"),
                    DevHandleKind::Directory(entries),
                    0,
                    0,
                    0o755,
                ))
            }
            ["input", name @ ("event0" | "event1")] => {
                let device = if *name == "event0" {
                    EvdevDevice::Keyboard
                } else {
                    EvdevDevice::Pointer
                };
                self.open_evdev(&format!("/input/{name}"), path, flags, device, caller)
            }
            _ => Err(FsError::NotFound),
        }
    }

    fn open_relative(
        &mut self,
        dirfd: HandleId,
        path: &str,
        flags: usize,
        caller: Caller,
    ) -> Result<HandleId, FsError> {
        if path.is_empty() {
            let h = self.handles.get(dirfd)?.clone();
            if let DevHandleKind::ShmFile { inode_id, .. } = h.kind {
                return self.reopen_shm_inode(inode_id, h.path, flags, caller);
            }
        }
        let base = self.path(dirfd)?.to_owned();
        let joined = join_relative_path(&base, path)?;
        self.open(&joined, flags, caller)
    }

    fn close(&mut self, id: HandleId) {
        if let Some(removed) = self.handles.remove(id)
            && let DevHandleKind::ShmFile { inode_id, .. } = removed.kind
        {
            if let Some(inode) = self.shm_inodes.get_mut(&inode_id) {
                inode.open_handles = inode.open_handles.saturating_sub(1);
            }
            self.reclaim_shm_if_unused(inode_id);
        }
    }

    fn read(&mut self, id: HandleId, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        self.read_with_flags(id, offset, buf, 0)
    }

    fn read_with_flags(
        &mut self,
        id: HandleId,
        offset: u64,
        buf: &mut [u8],
        _fcntl_flags: u32,
    ) -> Result<usize, FsError> {
        let is_evdev = matches!(self.handles.get(id)?.kind, DevHandleKind::Evdev { .. });
        if is_evdev {
            let h = self.handles.get_mut(id)?;
            let DevHandleKind::Evdev {
                readable,
                ref mut queue,
                ..
            } = h.kind
            else {
                return Err(FsError::BadHandle);
            };
            if !readable {
                return Err(FsError::BadHandle);
            }
            if buf.len() < evdev::InputEvent::WIRE_SIZE {
                return Err(FsError::InvalidArgument);
            }
            if queue.is_empty() {
                return Err(FsError::WouldBlock);
            }
            let max_events = buf.len() / evdev::InputEvent::WIRE_SIZE;
            let mut written = 0usize;
            for _ in 0..max_events {
                let Some(ev) = queue.pop_front() else {
                    break;
                };
                let bytes = ev.to_bytes();
                let next = written.saturating_add(evdev::InputEvent::WIRE_SIZE);
                buf[written..next].copy_from_slice(&bytes);
                written = next;
            }
            return Ok(written);
        }
        let kind = self.handles.get(id)?.kind.clone();
        match kind {
            DevHandleKind::Directory(_) => Err(FsError::IsDirectory),
            DevHandleKind::Symlink(target) => Ok(read_slice_at(target.as_bytes(), offset, buf)),
            DevHandleKind::Null => Ok(0),
            DevHandleKind::Zero | DevHandleKind::Full => {
                buf.fill(0);
                Ok(buf.len())
            }
            DevHandleKind::Random => self.backend.fill_random(buf),
            DevHandleKind::Evdev { .. } => Err(FsError::BadHandle),
            DevHandleKind::ShmFile {
                inode_id, readable, ..
            } => {
                if !readable {
                    return Err(FsError::BadHandle);
                }
                let file = self.shm_inodes.get(&inode_id).ok_or(FsError::NotFound)?;
                Ok(file.read_at(offset, buf))
            }
        }
    }

    fn write(&mut self, id: HandleId, offset: u64, buf: &[u8]) -> Result<usize, FsError> {
        self.write_with_flags(id, offset, buf, 0)
    }

    fn write_with_flags(
        &mut self,
        id: HandleId,
        offset: u64,
        buf: &[u8],
        fcntl_flags: u32,
    ) -> Result<usize, FsError> {
        let kind = self.handles.get(id)?.kind.clone();
        match kind {
            DevHandleKind::Directory(_) => Err(FsError::IsDirectory),
            DevHandleKind::Symlink(_) => Err(FsError::BadHandle),
            DevHandleKind::Null | DevHandleKind::Zero => Ok(buf.len()),
            DevHandleKind::Random => self.backend.write_random(buf),
            DevHandleKind::Full => Err(FsError::NoSpace),
            DevHandleKind::Evdev {
                device, writable, ..
            } => {
                if !writable {
                    return Err(FsError::BadHandle);
                }
                if buf.is_empty() || !buf.len().is_multiple_of(evdev::InputEvent::WIRE_SIZE) {
                    return Err(FsError::InvalidArgument);
                }
                let mut events = Vec::with_capacity(buf.len() / evdev::InputEvent::WIRE_SIZE);
                for chunk in buf.chunks_exact(evdev::InputEvent::WIRE_SIZE) {
                    let arr: [u8; evdev::InputEvent::WIRE_SIZE] =
                        chunk.try_into().map_err(|_| FsError::InvalidArgument)?;
                    events.push(evdev::InputEvent::from_bytes(&arr));
                }
                self.push_evdev_events(device, &events);
                Ok(buf.len())
            }
            DevHandleKind::ShmFile {
                inode_id, writable, ..
            } => {
                if !writable {
                    return Err(FsError::BadHandle);
                }
                let cur_len = self.shm_inodes.get(&inode_id).ok_or(FsError::NotFound)?.len;
                let start = if (fcntl_flags as usize & O_APPEND) != 0 {
                    cur_len
                } else {
                    usize::try_from(offset).map_err(|_| FsError::NoSpace)?
                };
                let end = start.checked_add(buf.len()).ok_or(FsError::NoSpace)?;
                if end > SHM_MAX_FILE_BYTES {
                    return Err(FsError::NoSpace);
                }
                let needed_pages = end.div_ceil(SHM_PAGE_SIZE);
                self.ensure_shm_pages(inode_id, needed_pages)?;
                let file = self
                    .shm_inodes
                    .get_mut(&inode_id)
                    .ok_or(FsError::NotFound)?;
                if start > file.len {
                    file.zero_range(file.len, start);
                }
                file.write_bytes_in_bounds(start, buf);
                if end > file.len {
                    file.len = end;
                }
                Ok(buf.len())
            }
        }
    }

    fn supports_append(&self, id: HandleId) -> bool {
        self.handles
            .get(id)
            .is_ok_and(|h| matches!(h.kind, DevHandleKind::ShmFile { .. }))
    }

    fn call(
        &mut self,
        id: HandleId,
        payload: &mut [u8],
        metadata: &[u64],
        _caller: Caller,
    ) -> Result<usize, FsError> {
        let h = self.handles.get_mut(id)?;
        let DevHandleKind::Evdev {
            device,
            ref mut grabbed,
            ref mut clock_id,
            ..
        } = h.kind
        else {
            return Err(FsError::NotTty);
        };
        if metadata.first().copied() != Some(evdev::EVDEV_CALL_TAG) {
            return Err(FsError::NotTty);
        }
        let Some(&req) = metadata.get(1) else {
            return Err(FsError::InvalidArgument);
        };
        let nr = ioc::nr(req as usize);
        match nr {
            evdev::NR_GVERSION => {
                if payload.len() < 4 {
                    return Err(FsError::InvalidArgument);
                }
                payload[..4].copy_from_slice(&evdev::EV_VERSION.to_ne_bytes());
                Ok(0)
            }
            evdev::NR_GID => {
                if payload.len() < 8 {
                    return Err(FsError::InvalidArgument);
                }
                let id_struct = evdev::InputId {
                    bustype: evdev::BUS_VIRTUAL,
                    vendor: 0x1AF4,
                    product: device.product_id(),
                    version: 0x0100,
                };
                payload[..8].copy_from_slice(&id_struct.to_bytes());
                Ok(0)
            }
            evdev::NR_GNAME => Ok(copy_cstr_to_payload(device.name(), payload)),
            evdev::NR_GPHYS => Ok(copy_cstr_to_payload(device.phys(), payload)),
            evdev::NR_GUNIQ => Ok(copy_cstr_to_payload(b"\0", payload)),
            evdev::NR_GPROP => {
                payload.fill(0);
                Ok(payload.len())
            }
            nr if (evdev::NR_GBIT_BASE..evdev::NR_GBIT_BASE + 0x20).contains(&nr) => {
                let ev_type = u16::from(nr.saturating_sub(evdev::NR_GBIT_BASE));
                payload.fill(0);
                match ev_type {
                    0 => {
                        evdev::set_bit(payload, usize::from(evdev::EV_SYN));
                        evdev::set_bit(payload, usize::from(evdev::EV_KEY));
                        if device == EvdevDevice::Pointer {
                            evdev::set_bit(payload, usize::from(evdev::EV_REL));
                            evdev::set_bit(payload, usize::from(evdev::EV_ABS));
                        }
                    }
                    evdev::EV_KEY => match device {
                        EvdevDevice::Keyboard => {
                            for scancode in 1u8..=u8::MAX {
                                if let Some(key) = map_orb_scancode_to_linux_key(scancode) {
                                    evdev::set_bit(payload, usize::from(key));
                                }
                            }
                        }
                        EvdevDevice::Pointer => {
                            evdev::set_bit(payload, usize::from(evdev::BTN_LEFT));
                            evdev::set_bit(payload, usize::from(evdev::BTN_RIGHT));
                            evdev::set_bit(payload, usize::from(evdev::BTN_MIDDLE));
                        }
                    },
                    evdev::EV_REL if device == EvdevDevice::Pointer => {
                        evdev::set_bit(payload, usize::from(evdev::REL_X));
                        evdev::set_bit(payload, usize::from(evdev::REL_Y));
                        evdev::set_bit(payload, usize::from(evdev::REL_HWHEEL));
                        evdev::set_bit(payload, usize::from(evdev::REL_WHEEL));
                    }
                    evdev::EV_ABS if device == EvdevDevice::Pointer => {
                        evdev::set_bit(payload, usize::from(evdev::ABS_X));
                        evdev::set_bit(payload, usize::from(evdev::ABS_Y));
                    }
                    _ => {}
                }
                Ok(payload.len())
            }
            nr if (evdev::NR_GABS_BASE..evdev::NR_GABS_BASE + 0x40).contains(&nr) => {
                if payload.len() < 24 {
                    return Err(FsError::InvalidArgument);
                }
                let axis = u16::from(nr.saturating_sub(evdev::NR_GABS_BASE));
                let info = if device == EvdevDevice::Pointer && axis == evdev::ABS_X {
                    evdev::InputAbsInfo {
                        value: self.last_abs_x,
                        minimum: 0,
                        maximum: EVDEV_ABS_MAX,
                        fuzz: 0,
                        flat: 0,
                        resolution: 0,
                    }
                } else if device == EvdevDevice::Pointer && axis == evdev::ABS_Y {
                    evdev::InputAbsInfo {
                        value: self.last_abs_y,
                        minimum: 0,
                        maximum: EVDEV_ABS_MAX,
                        fuzz: 0,
                        flat: 0,
                        resolution: 0,
                    }
                } else {
                    evdev::InputAbsInfo::default()
                };
                payload[..24].copy_from_slice(&info.to_bytes());
                Ok(0)
            }
            evdev::NR_GRAB => {
                if payload.len() >= 4 {
                    let v = i32::from_ne_bytes(
                        payload[..4]
                            .try_into()
                            .map_err(|_| FsError::InvalidArgument)?,
                    );
                    *grabbed = v != 0;
                }
                Ok(0)
            }
            evdev::NR_SCLOCKID => {
                if payload.len() < 4 {
                    return Err(FsError::InvalidArgument);
                }
                let requested = u32::from_ne_bytes(
                    payload[..4]
                        .try_into()
                        .map_err(|_| FsError::InvalidArgument)?,
                );
                if !matches!(
                    requested,
                    EVDEV_CLOCK_REALTIME | EVDEV_CLOCK_MONOTONIC | EVDEV_CLOCK_BOOTTIME
                ) {
                    return Err(FsError::InvalidArgument);
                }
                *clock_id = requested;
                Ok(0)
            }
            _ => Err(FsError::NotTty),
        }
    }

    fn fevent(&mut self, id: HandleId, flags: EventFlags) -> Result<EventFlags, FsError> {
        let h = self.handles.get(id)?;
        let DevHandleKind::Evdev {
            writable,
            ref queue,
            ..
        } = h.kind
        else {
            return Err(FsError::NotPermitted);
        };
        let mut out = EventFlags::empty();
        if flags.contains(EVENT_READ) && !queue.is_empty() {
            out |= EVENT_READ;
        }
        if flags.contains(EVENT_WRITE) && writable {
            out |= EVENT_WRITE;
        }
        Ok(out)
    }

    fn mmap_prep(
        &mut self,
        id: HandleId,
        offset: u64,
        size: usize,
        flags: MapFlags,
    ) -> Result<usize, FsError> {
        let kind = self.handles.get(id)?.kind.clone();
        let DevHandleKind::ShmFile {
            inode_id,
            readable,
            writable,
        } = kind
        else {
            return Err(FsError::Unsupported);
        };
        if size == 0 || !offset.is_multiple_of(SHM_PAGE_SIZE as u64) {
            return Err(FsError::InvalidArgument);
        }
        if !readable {
            return Err(FsError::PermissionDenied);
        }
        if flags.contains(MapFlags::MAP_SHARED) && flags.contains(MapFlags::PROT_WRITE) && !writable
        {
            return Err(FsError::PermissionDenied);
        }
        let off_usize = usize::try_from(offset).map_err(|_| FsError::InvalidArgument)?;
        let end = off_usize
            .checked_add(size)
            .ok_or(FsError::InvalidArgument)?;
        let start_page = off_usize / SHM_PAGE_SIZE;
        let end_page = end.div_ceil(SHM_PAGE_SIZE);
        self.ensure_shm_pages(inode_id, end_page)?;
        let file = self
            .shm_inodes
            .get_mut(&inode_id)
            .ok_or(FsError::NotFound)?;
        for count in &mut file.page_map_counts[start_page..end_page] {
            *count = count.saturating_add(1);
        }
        let base_addr = file.pages.as_ptr() as usize;
        base_addr
            .checked_add(off_usize)
            .ok_or(FsError::InvalidArgument)
    }

    fn munmap(&mut self, id: HandleId, offset: u64, size: usize) -> Result<(), FsError> {
        let kind = self.handles.get(id)?.kind.clone();
        if let DevHandleKind::ShmFile { inode_id, .. } = kind {
            if size > 0
                && let Ok(off_usize) = usize::try_from(offset)
                && let Some(end) = off_usize.checked_add(size)
                && let Some(file) = self.shm_inodes.get_mut(&inode_id)
            {
                let start_page = off_usize / SHM_PAGE_SIZE;
                let end_page = end.div_ceil(SHM_PAGE_SIZE).min(file.page_map_counts.len());
                if start_page < end_page {
                    for count in &mut file.page_map_counts[start_page..end_page] {
                        *count = count.saturating_sub(1);
                    }
                }
            }
            self.trim_unmapped_shm_pages(inode_id);
            self.reclaim_shm_if_unused(inode_id);
        }
        Ok(())
    }

    fn truncate(&mut self, id: HandleId, len: u64) -> Result<(), FsError> {
        let kind = self.handles.get(id)?.kind.clone();
        match kind {
            DevHandleKind::ShmFile {
                inode_id, writable, ..
            } => {
                if !writable {
                    return Err(FsError::InvalidArgument);
                }
                let new_len = usize::try_from(len).map_err(|_| FsError::NoSpace)?;
                self.resize_shm_inode(inode_id, new_len)
            }
            _ => Err(FsError::ReadOnly),
        }
    }

    fn unlink(
        &mut self,
        dirfd: HandleId,
        path: &str,
        flags: usize,
        caller: Caller,
    ) -> Result<(), FsError> {
        let base = self.path(dirfd)?.to_owned();
        let full = join_relative_path(&base, path)?;
        let Some(name) = full.strip_prefix("/shm/") else {
            return Err(FsError::ReadOnly);
        };
        if name.is_empty() || name.contains('/') {
            return Err(FsError::NotFound);
        }
        let &inode_id = self.shm_names.get(name).ok_or(FsError::NotFound)?;
        if (flags & AT_REMOVEDIR) != 0 {
            return Err(FsError::NotDirectory);
        }
        let file = self.shm_inodes.get(&inode_id).ok_or(FsError::NotFound)?;
        // `/dev/shm` carries the sticky bit (0o1777): only root or the file
        // owner may unlink an entry.
        if caller.uid != 0 && caller.uid != file.uid {
            return Err(FsError::NotPermitted);
        }
        self.shm_names.remove(name);
        if let Some(inode) = self.shm_inodes.get_mut(&inode_id) {
            inode.unlinked = true;
        }
        self.reclaim_shm_if_unused(inode_id);
        Ok(())
    }

    fn path(&self, id: HandleId) -> Result<&str, FsError> {
        Ok(&self.handles.get(id)?.path)
    }

    fn stat(&self, id: HandleId) -> Result<Stat, FsError> {
        let h = self.handles.get(id)?;
        let (ino, kind, size, uid, gid, perm) = match &h.kind {
            DevHandleKind::Directory(_) => (
                synthetic_inode(DEVFS_SALT, &h.path),
                NodeKind::Directory,
                0,
                h.uid,
                h.gid,
                h.perm,
            ),
            DevHandleKind::Symlink(target) => (
                synthetic_inode(DEVFS_SALT, &h.path),
                NodeKind::Symlink,
                target.len() as u64,
                h.uid,
                h.gid,
                h.perm,
            ),
            DevHandleKind::Null
            | DevHandleKind::Zero
            | DevHandleKind::Full
            | DevHandleKind::Random
            | DevHandleKind::Evdev { .. } => (
                synthetic_inode(DEVFS_SALT, &h.path),
                NodeKind::CharDevice,
                0,
                h.uid,
                h.gid,
                h.perm,
            ),
            DevHandleKind::ShmFile { inode_id, .. } => {
                let f = self.shm_inodes.get(inode_id);
                let sz = f.map_or(0, |f| f.len as u64);
                let u = f.map_or(h.uid, |f| f.uid);
                let g = f.map_or(h.gid, |f| f.gid);
                let p = f.map_or(h.perm, |f| f.perm);
                (shm_inode_number(*inode_id), NodeKind::Regular, sz, u, g, p)
            }
        };
        let mut st = make_stat(ino, kind, perm, uid, gid, size);
        if let Some((major, minor)) = char_dev_rdev(&h.kind, &h.path) {
            st.st_dev = (major << 8) | (minor & 0xff);
        }
        Ok(st)
    }

    fn statvfs(&self, id: HandleId) -> Result<StatVfs, FsError> {
        let _ = self.handles.get(id)?;
        let total_blocks = (self.shm_total_cap as u64) / (SHM_PAGE_SIZE as u64);
        let used_blocks = (self.shm_allocated_bytes as u64).div_ceil(SHM_PAGE_SIZE as u64);
        let free_blocks = total_blocks.saturating_sub(used_blocks);
        Ok(StatVfs {
            f_bsize: SHM_PAGE_SIZE as u32,
            f_blocks: total_blocks,
            f_bfree: free_blocks,
            f_bavail: free_blocks,
        })
    }

    fn entries(&self, id: HandleId) -> Result<Vec<DirRecord>, FsError> {
        let h = self.handles.get(id)?;
        match &h.kind {
            DevHandleKind::Directory(entries) => Ok(entries.clone()),
            _ => Err(FsError::NotDirectory),
        }
    }

    fn external_event_fd(&mut self) -> Option<usize> {
        self.backend.external_event_fd()
    }

    fn poll_external_events(&mut self) {
        let batches = self.backend.drain_input_events();
        for (device, events) in batches {
            self.push_evdev_events(device, &events);
        }
    }

    fn drain_readable_notifications(&mut self) -> Vec<HandleId> {
        std::mem::take(&mut self.readable_notifications)
    }
}

fn shm_inode_number(inode_id: u64) -> u64 {
    DEVFS_SALT ^ inode_id.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

fn dir_rec(full_path: &str, name: &str, kind: NodeKind) -> DirRecord {
    DirRecord {
        ino: synthetic_inode(DEVFS_SALT, full_path),
        name: name.to_owned(),
        kind,
    }
}

fn check_perm(
    uid: u32,
    gid: u32,
    perm: u16,
    caller: Caller,
    want_read: bool,
    want_write: bool,
) -> Result<(), FsError> {
    if caller.uid == 0 {
        return Ok(());
    }
    let shift = if caller.uid == uid {
        6
    } else if caller.gid == gid {
        3
    } else {
        0
    };
    let bits = (perm >> shift) & 0o7;
    if want_read && (bits & 0o4) == 0 {
        return Err(FsError::PermissionDenied);
    }
    if want_write && (bits & 0o2) == 0 {
        return Err(FsError::PermissionDenied);
    }
    Ok(())
}

fn copy_cstr_to_payload(src: &[u8], dst: &mut [u8]) -> usize {
    if dst.is_empty() {
        return 0;
    }
    let n = src.len().min(dst.len());
    dst[..n].copy_from_slice(&src[..n]);
    if n < dst.len() {
        dst[n..].fill(0);
    } else if let Some(last) = dst.last_mut() {
        *last = 0;
    }
    n
}

fn char_dev_rdev(kind: &DevHandleKind, path: &str) -> Option<(u64, u64)> {
    match kind {
        DevHandleKind::Null => Some((1, 3)),
        DevHandleKind::Zero => Some((1, 5)),
        DevHandleKind::Full => Some((1, 7)),
        DevHandleKind::Random => Some((1, if path == "/urandom" { 9 } else { 8 })),
        DevHandleKind::Evdev { device, .. } => Some((evdev::INPUT_MAJOR, device.minor())),
        DevHandleKind::Directory(_) | DevHandleKind::Symlink(_) | DevHandleKind::ShmFile { .. } => {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syscall::flag::O_RDWR;

    #[test]
    fn null_zero_full_and_random_behave_per_spec() {
        let mut fs = DevFs::new(MockDevBackend::default());
        let caller = Caller::new(10, 1000, 1000);

        let null_fd = fs.open("null", O_RDWR, caller).expect("null");
        let mut buf = [0xaa; 4];
        assert_eq!(fs.read(null_fd, 0, &mut buf).expect("read null"), 0);
        assert_eq!(fs.write(null_fd, 0, b"hello").expect("write null"), 5);

        let zero_fd = fs.open("zero", O_RDWR, caller).expect("zero");
        assert_eq!(fs.read(zero_fd, 0, &mut buf).expect("read zero"), 4);
        assert_eq!(buf, [0; 4]);
        assert_eq!(fs.write(zero_fd, 0, b"drop").expect("write zero"), 4);

        let full_fd = fs.open("full", O_RDWR, caller).expect("full");
        buf = [0xff; 4];
        assert_eq!(fs.read(full_fd, 0, &mut buf).expect("read full"), 4);
        assert_eq!(buf, [0; 4]);
        assert_eq!(
            fs.write(full_fd, 0, b"x").expect_err("enospc"),
            FsError::NoSpace
        );

        let rand_fd = fs.open("urandom", O_RDONLY, caller).expect("urandom");
        assert_eq!(fs.read(rand_fd, 0, &mut buf).expect("read rand"), 4);
        assert_ne!(buf, [0; 4]);
    }

    #[test]
    fn shm_supports_create_write_truncate_and_sticky_unlink() {
        let mut fs = DevFs::new(MockDevBackend::default());
        let alice = Caller::new(10, 1000, 1000);
        let bob = Caller::new(11, 2000, 2000);

        let fd = fs
            .open("shm/wayland-0", O_RDWR | O_CREAT | O_EXCL | 0o600, alice)
            .expect("create shm");
        assert_eq!(fs.write(fd, 0, b"shm-payload").expect("write"), 11);

        let mut out = [0u8; 16];
        let n = fs.read(fd, 0, &mut out).expect("read");
        assert_eq!(&out[..n], b"shm-payload");

        fs.truncate(fd, 3).expect("truncate");
        assert_eq!(fs.stat(fd).expect("stat").st_size, 3);

        // Bob cannot open or unlink Alice's 0600 file in sticky /dev/shm.
        assert_eq!(
            fs.open("shm/wayland-0", O_RDONLY, bob).expect_err("eacces"),
            FsError::PermissionDenied
        );
        let root = fs.open("/", O_RDONLY | O_DIRECTORY, bob).expect("root");
        assert_eq!(
            fs.unlink(root, "shm/wayland-0", 0, bob).expect_err("eperm"),
            FsError::NotPermitted
        );

        // Alice can unlink her own entry.
        fs.unlink(root, "shm/wayland-0", 0, alice).expect("unlink");
        assert_eq!(
            fs.open("shm/wayland-0", O_RDONLY, alice).expect_err("gone"),
            FsError::NotFound
        );
    }

    #[test]
    fn fd_and_stdio_symlinks_redirect_to_proc_self_fd() {
        let mut fs = DevFs::new(MockDevBackend::default());
        let caller = Caller::root();

        let stdin = fs
            .open("stdin", O_SYMLINK | O_RDONLY, caller)
            .expect("stdin");
        let mut buf = [0u8; 32];
        let n = fs.read(stdin, 0, &mut buf).expect("read");
        assert_eq!(&buf[..n], b"/proc/self/fd/0");

        let fd3 = fs.open("fd/3", O_SYMLINK | O_RDONLY, caller).expect("fd/3");
        let n = fs.read(fd3, 0, &mut buf).expect("read");
        assert_eq!(&buf[..n], b"/proc/self/fd/3");

        assert_eq!(
            fs.open("stdin", O_RDONLY, caller).expect_err("exdev"),
            FsError::CrossSchemeSymlink
        );
    }

    #[test]
    fn shm_append_rmdir_stale_fd_quota_and_mmap_prep_work() {
        let mut fs = DevFs::with_shm_quota(MockDevBackend::default(), 2 * SHM_PAGE_SIZE);
        let alice = Caller::new(10, 1000, 1000);
        let bob = Caller::new(11, 2000, 2000);

        // O_APPEND appends at end instead of overwriting offset 0.
        let fd_a = fs
            .open("shm/app", O_RDWR | O_CREAT | O_EXCL | 0o600, alice)
            .expect("create app");
        assert!(fs.supports_append(fd_a));
        assert_eq!(fs.write_with_flags(fd_a, 0, b"abc", 0).expect("w1"), 3);
        assert_eq!(
            fs.write_with_flags(fd_a, 0, b"X", O_APPEND as u32)
                .expect("w2"),
            1
        );
        let mut buf = [0u8; 8];
        let n = fs.read(fd_a, 0, &mut buf).expect("read");
        assert_eq!(&buf[..n], b"abcX");

        // AT_REMOVEDIR rejects regular shm files with ENOTDIR and preserves file.
        let root = fs.open("/", O_RDONLY | O_DIRECTORY, alice).expect("root");
        assert_eq!(
            fs.unlink(root, "shm/app", AT_REMOVEDIR, alice)
                .expect_err("enotdir"),
            FsError::NotDirectory
        );
        assert_eq!(fs.stat(fd_a).expect("still exists").st_size, 4);

        // Stale descriptor isolation: unlink + recreate by Bob does NOT expose
        // Bob's file to Alice's old descriptor.
        fs.unlink(root, "shm/app", 0, alice).expect("unlink");
        let fd_b = fs
            .open("shm/app", O_RDWR | O_CREAT | O_EXCL | 0o600, bob)
            .expect("bob create");
        assert_eq!(fs.write(fd_b, 0, b"secret").expect("bob write"), 6);
        let n = fs.read(fd_a, 0, &mut buf).expect("alice still reads old");
        assert_eq!(&buf[..n], b"abcX");
        assert_ne!(
            fs.stat(fd_a).expect("stat a").st_ino,
            fs.stat(fd_b).expect("stat b").st_ino
        );

        // Global quota cap: two files already use 2 pages (8 KiB); a third fails with NoSpace.
        let fd_c = fs
            .open("shm/over", O_RDWR | O_CREAT | O_EXCL | 0o600, bob)
            .expect("over");
        assert_eq!(
            fs.truncate(fd_c, 4096).expect_err("quota"),
            FsError::NoSpace
        );
        // Closing Alice's unlinked descriptor frees its backing page.
        fs.close(fd_a);
        fs.truncate(fd_c, 4096).expect("freed quota");

        // MAP_SHARED mmap_prep returns a page-aligned backing address and
        // rejects writable shared mappings on read-only handles.
        let addr = fs
            .mmap_prep(
                fd_c,
                0,
                4096,
                MapFlags::MAP_SHARED | MapFlags::PROT_READ | MapFlags::PROT_WRITE,
            )
            .expect("mmap_prep");
        assert_eq!(addr % SHM_PAGE_SIZE, 0);
        let ro = fs.open("shm/over", O_RDONLY, bob).expect("ro");
        assert_eq!(
            fs.mmap_prep(
                ro,
                0,
                4096,
                MapFlags::MAP_SHARED | MapFlags::PROT_READ | MapFlags::PROT_WRITE
            )
            .expect_err("eacces"),
            FsError::PermissionDenied
        );
        fs.munmap(fd_c, 0, 4096).expect("munmap");
        fs.close(ro);
        fs.close(fd_b);
        fs.close(fd_c);
    }

    #[test]
    fn shm_partial_unmap_pins_remaining_pages_and_final_unmap_refunds_quota() {
        let mut fs = DevFs::with_shm_quota(MockDevBackend::default(), 2 * SHM_PAGE_SIZE);
        let alice = Caller::new(10, 1000, 1000);

        let fd = fs
            .open("shm/two", O_RDWR | O_CREAT | O_EXCL | 0o600, alice)
            .expect("create");
        fs.truncate(fd, (2 * SHM_PAGE_SIZE) as u64)
            .expect("grow 2p");

        // Map both pages, then partially unmap only page 0.
        let _addr = fs
            .mmap_prep(
                fd,
                0,
                2 * SHM_PAGE_SIZE,
                MapFlags::MAP_SHARED | MapFlags::PROT_READ | MapFlags::PROT_WRITE,
            )
            .expect("map 2p");
        fs.munmap(fd, 0, SHM_PAGE_SIZE).expect("unmap page 0");

        // Page 1 is still mapped, so resizing beyond 2 pages must stay Busy.
        assert_eq!(
            fs.truncate(fd, (3 * SHM_PAGE_SIZE) as u64)
                .expect_err("busy"),
            FsError::Busy
        );

        // Truncate logical length to 0 while still mapped, then unmap page 1.
        fs.truncate(fd, 0).expect("shrink to 0 while mapped");
        assert_eq!(fs.statvfs(fd).expect("statvfs").f_bfree, 0);
        fs.munmap(fd, SHM_PAGE_SIZE as u64, SHM_PAGE_SIZE)
            .expect("unmap page 1");

        // Final unmap trims backing pages to logical length (0) and refunds full quota
        // even while the file remains linked.
        assert_eq!(fs.statvfs(fd).expect("statvfs after unmap").f_bfree, 2);
        let fd2 = fs
            .open("shm/other", O_RDWR | O_CREAT | O_EXCL | 0o600, alice)
            .expect("other");
        fs.truncate(fd2, (2 * SHM_PAGE_SIZE) as u64)
            .expect("quota refunded");
        fs.close(fd2);
        fs.close(fd);
    }

    #[test]
    fn evdev_and_drm_nodes_expose_linux_rdev_ioctls_and_event_queue() {
        let mut fs = DevFs::new(MockDevBackend::default());
        let root = Caller::root();
        let user = Caller::new(10, 1000, 1000);

        // `/dev/dri/card0` redirects to the active display VT handle when present.
        let dri_dir = fs.open("dri", O_RDONLY | O_DIRECTORY, root).expect("dri");
        let dri_names: Vec<String> = fs
            .entries(dri_dir)
            .expect("entries")
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(dri_names, vec![String::from("card0")]);
        let card = fs.open("dri/card0", O_SYMLINK, root).expect("card0 link");
        let mut link_buf = [0u8; 64];
        let n = fs.read(card, 0, &mut link_buf).expect("readlink");
        assert_eq!(&link_buf[..n], b"/scheme/display.virtio-gpu/7/0");
        // `O_SYMLINK` (used by `readlink`) must NOT trigger VT activation.
        assert!(fs.backend.opened_drm_cards.is_empty());
        fs.close(card);
        fs.close(dri_dir);

        // `/dev/input/event0` (keyboard, 13:64) and `event1` (pointer, 13:65).
        // Non-root opens for read or write are rejected (prevents keylogging),
        // while `O_STAT` remains permitted.
        assert_eq!(
            fs.open("input/event0", O_RDONLY, user)
                .expect_err("non-root read"),
            FsError::PermissionDenied
        );
        assert_eq!(
            fs.open("input/event0", O_RDWR, user)
                .expect_err("non-root write"),
            FsError::PermissionDenied
        );
        let ev_stat_only = fs.open("input/event0", O_STAT, user).expect("O_STAT");
        fs.close(ev_stat_only);

        let ev_rd = fs.open("input/event0", O_RDONLY, root).expect("ev_rd");
        let ev_rd_rt = fs.open("input/event0", O_RDONLY, root).expect("ev_rd_rt");
        let ev_wr = fs.open("input/event0", O_RDWR, root).expect("ev_wr");
        let st = fs.stat(ev_rd).expect("stat");
        assert_eq!(st.st_dev >> 8, evdev::INPUT_MAJOR);
        assert_eq!(st.st_dev & 0xff, evdev::EVDEV_MINOR_BASE);

        // Select CLOCK_REALTIME on `ev_rd_rt`, keep CLOCK_MONOTONIC on `ev_rd`,
        // and verify unsupported clock IDs return InvalidArgument.
        let req_clk = u64::from(ioc::encode(
            ioc::WRITE,
            evdev::IOCTL_BASE,
            evdev::NR_SCLOCKID,
            4,
        ));
        let mut clk_rt = EVDEV_CLOCK_REALTIME.to_ne_bytes();
        assert_eq!(
            fs.call(
                ev_rd_rt,
                &mut clk_rt,
                &[evdev::EVDEV_CALL_TAG, req_clk],
                user
            )
            .expect("EVIOCSCLOCKID realtime"),
            0
        );
        let mut clk_bad = 99u32.to_ne_bytes();
        assert_eq!(
            fs.call(
                ev_rd_rt,
                &mut clk_bad,
                &[evdev::EVDEV_CALL_TAG, req_clk],
                user
            )
            .expect_err("unsupported clock"),
            FsError::InvalidArgument
        );

        // Empty read returns WouldBlock and fevent reports no EVENT_READ.
        let mut raw = [0u8; 24];
        assert_eq!(
            fs.read_with_flags(ev_rd, 0, &mut raw, 0)
                .expect_err("empty"),
            FsError::WouldBlock
        );
        assert_eq!(
            fs.fevent(ev_rd, EVENT_READ).expect("fevent"),
            EventFlags::empty()
        );

        // EVIOCGVERSION, EVIOCGNAME, and EVIOCGBIT ioctls via `call`.
        let mut ver = [0u8; 4];
        let req_ver = u64::from(ioc::encode(
            ioc::READ,
            evdev::IOCTL_BASE,
            evdev::NR_GVERSION,
            4,
        ));
        assert_eq!(
            fs.call(ev_rd, &mut ver, &[evdev::EVDEV_CALL_TAG, req_ver], user)
                .expect("EVIOCGVERSION"),
            0
        );
        assert_eq!(u32::from_ne_bytes(ver), evdev::EV_VERSION);

        let mut name_buf = [0u8; 32];
        let req_name = u64::from(ioc::encode(
            ioc::READ,
            evdev::IOCTL_BASE,
            evdev::NR_GNAME,
            32,
        ));
        let name_len = fs
            .call(
                ev_rd,
                &mut name_buf,
                &[evdev::EVDEV_CALL_TAG, req_name],
                user,
            )
            .expect("EVIOCGNAME");
        assert!(name_len > 0);
        assert!(name_buf.starts_with(b"Ferric Virtual Keyboard\0"));

        let mut evbits = [0u8; 4];
        let req_bits = u64::from(ioc::encode(
            ioc::READ,
            evdev::IOCTL_BASE,
            evdev::NR_GBIT_BASE,
            4,
        ));
        assert_eq!(
            fs.call(ev_rd, &mut evbits, &[evdev::EVDEV_CALL_TAG, req_bits], user)
                .expect("EVIOCGBIT"),
            4
        );
        assert_ne!(evbits[0] & (1 << evdev::EV_KEY), 0);

        // Root write injects an InputEvent broadcast to open readers, stamped
        // with each reader's selected clock and queued for readiness wakeup.
        let sent = evdev::InputEvent {
            tv_sec: 1,
            tv_usec: 2,
            type_: evdev::EV_KEY,
            code: 30,
            value: 1,
        };
        assert_eq!(
            fs.write_with_flags(ev_wr, 0, &sent.to_bytes(), 0)
                .expect("inject"),
            24
        );
        let notified = fs.drain_readable_notifications();
        assert!(notified.contains(&ev_rd));
        assert!(notified.contains(&ev_rd_rt));
        assert_eq!(fs.fevent(ev_rd, EVENT_READ).expect("fevent"), EVENT_READ);

        assert_eq!(fs.read_with_flags(ev_rd, 0, &mut raw, 0).expect("read"), 24);
        let got_mono = evdev::InputEvent::from_bytes(&raw);
        assert_eq!(got_mono.type_, evdev::EV_KEY);
        assert_eq!(got_mono.code, 30);
        assert_eq!(got_mono.value, 1);
        assert_eq!((got_mono.tv_sec, got_mono.tv_usec), (42, 654_321));

        assert_eq!(
            fs.read_with_flags(ev_rd_rt, 0, &mut raw, 0)
                .expect("read rt"),
            24
        );
        let got_rt = evdev::InputEvent::from_bytes(&raw);
        assert_eq!(got_rt.type_, evdev::EV_KEY);
        assert_eq!(got_rt.code, 30);
        assert_eq!(got_rt.value, 1);
        assert_eq!((got_rt.tv_sec, got_rt.tv_usec), (1_700_000_000, 123_456));

        fs.close(ev_rd);
        fs.close(ev_rd_rt);
        fs.close(ev_wr);
    }

    #[test]
    fn orb_input_translator_and_multi_card_drm_match_sysfs() {
        let mut tr = OrbInputTranslator::default();
        // Key A (scancode 0x1E = 30) pressed
        let (dev, evs) = tr
            .translate(1, 'a' as i64, 0x1E | 0x100)
            .expect("key press");
        assert_eq!(dev, EvdevDevice::Keyboard);
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].type_, evdev::EV_KEY);
        assert_eq!(evs[0].code, 30);
        assert_eq!(evs[0].value, 1);
        assert_eq!(evs[1].type_, evdev::EV_SYN);

        // Explicit mapping for navigation, keypad, and media keys:
        assert_eq!(map_orb_scancode_to_linux_key(0x48), Some(103)); // K_UP -> KEY_UP
        assert_eq!(map_orb_scancode_to_linux_key(0x50), Some(108)); // K_DOWN -> KEY_DOWN
        assert_eq!(map_orb_scancode_to_linux_key(0x4B), Some(105)); // K_LEFT -> KEY_LEFT
        assert_eq!(map_orb_scancode_to_linux_key(0x4D), Some(106)); // K_RIGHT -> KEY_RIGHT
        assert_eq!(map_orb_scancode_to_linux_key(0x78), Some(72)); // K_NUM_8 -> KEY_KP8
        assert_eq!(map_orb_scancode_to_linux_key(0x7F), Some(96)); // K_NUM_ENTER -> KEY_KPENTER
        assert_eq!(map_orb_scancode_to_linux_key(0xB0), Some(115)); // K_VOLUME_UP -> KEY_VOLUMEUP
        assert_eq!(map_orb_scancode_to_linux_key(0xA2), Some(164)); // K_MEDIA_PLAY_PAUSE -> KEY_PLAYPAUSE

        // Relative pointer move + absolute move + button press
        let (dev, rel) = tr.translate(11, 5, -3).expect("mouse rel");
        assert_eq!(dev, EvdevDevice::Pointer);
        assert_eq!(rel.len(), 3);
        assert_eq!((rel[0].code, rel[0].value), (evdev::REL_X, 5));
        assert_eq!((rel[1].code, rel[1].value), (evdev::REL_Y, -3));

        let (dev, abs_evs) = tr.translate(2, 16_384, 32_768).expect("mouse abs");
        assert_eq!(dev, EvdevDevice::Pointer);
        assert_eq!((abs_evs[0].code, abs_evs[0].value), (evdev::ABS_X, 16_384));
        assert_eq!((abs_evs[1].code, abs_evs[1].value), (evdev::ABS_Y, 32_768));

        let (dev, btn) = tr.translate(3, 0x05, 0).expect("left+right btn");
        assert_eq!(dev, EvdevDevice::Pointer);
        assert_eq!(btn.len(), 3);
        assert_eq!((btn[0].code, btn[0].value), (evdev::BTN_LEFT, 1));
        assert_eq!((btn[1].code, btn[1].value), (evdev::BTN_RIGHT, 1));

        // Feed translated native input through `DevFs::poll_external_events`.
        let schemes = vec![
            String::from("display.vesa"),
            String::from("display.virtio-gpu"),
            String::from("input"),
        ];
        let cards = crate::enumerate_drm_cards(&schemes);
        assert_eq!(
            cards,
            vec![
                String::from("display.virtio-gpu"),
                String::from("display.vesa"),
            ]
        );
        let sys_cards = crate::sysfs::class_entries("drm", &schemes);
        let backend = MockDevBackend {
            drm_targets: cards
                .iter()
                .enumerate()
                .map(|(idx, c)| format!("/scheme/{c}/7/{idx}"))
                .collect(),
            pending_inputs: vec![
                (EvdevDevice::Keyboard, evs),
                (EvdevDevice::Pointer, abs_evs),
            ],
            ..MockDevBackend::default()
        };
        let mut fs = DevFs::new(backend);
        let root = Caller::root();
        let dri = fs.open("dri", 0, root).expect("dri");
        let dev_cards: Vec<String> = fs
            .entries(dri)
            .expect("entries")
            .into_iter()
            .map(|e| e.name)
            .collect();
        let sys_names: Vec<String> = sys_cards.into_iter().map(|(n, _)| n).collect();
        assert_eq!(dev_cards, sys_names);
        assert_eq!(
            dev_cards,
            vec![String::from("card0"), String::from("card1")]
        );
        let c1 = fs.open("dri/card1", O_SYMLINK, root).expect("card1");
        let mut link = [0u8; 64];
        let n = fs.read(c1, 0, &mut link).expect("readlink card1");
        assert_eq!(&link[..n], b"/scheme/display.vesa/7/1");
        fs.close(c1);
        fs.close(dri);

        let kbd = fs.open("input/event0", O_RDONLY, root).expect("kbd");
        let ptr = fs.open("input/event1", O_RDONLY, root).expect("ptr");
        // Verify keyboard EVIOCGBIT(EV_KEY) advertises mapped media & nav keys.
        let mut keybits = [0u8; 32];
        let req_keybits = u64::from(ioc::encode(
            ioc::READ,
            evdev::IOCTL_BASE,
            evdev::NR_GBIT_BASE + evdev::EV_KEY as u8,
            32,
        ));
        assert_eq!(
            fs.call(
                kbd,
                &mut keybits,
                &[evdev::EVDEV_CALL_TAG, req_keybits],
                root
            )
            .expect("EVIOCGBIT(EV_KEY)"),
            32
        );
        assert_ne!(keybits[103 / 8] & (1 << (103 % 8)), 0); // KEY_UP
        assert_ne!(keybits[164 / 8] & (1 << (164 % 8)), 0); // KEY_PLAYPAUSE

        fs.poll_external_events();
        let notes = fs.drain_readable_notifications();
        assert!(notes.contains(&kbd));
        assert!(notes.contains(&ptr));

        // Verify pointer EVIOCGABS(ABS_X) exposes 0..=65535 and tracks last value.
        let mut abs_x_buf = [0u8; 24];
        let req_abs_x = u64::from(ioc::encode(
            ioc::READ,
            evdev::IOCTL_BASE,
            evdev::NR_GABS_BASE + evdev::ABS_X as u8,
            24,
        ));
        assert_eq!(
            fs.call(
                ptr,
                &mut abs_x_buf,
                &[evdev::EVDEV_CALL_TAG, req_abs_x],
                root
            )
            .expect("EVIOCGABS(ABS_X)"),
            0
        );
        let abs_val = i32::from_ne_bytes(abs_x_buf[0..4].try_into().expect("val"));
        let abs_min = i32::from_ne_bytes(abs_x_buf[4..8].try_into().expect("min"));
        let abs_max = i32::from_ne_bytes(abs_x_buf[8..12].try_into().expect("max"));
        assert_eq!((abs_val, abs_min, abs_max), (16_384, 0, EVDEV_ABS_MAX));

        // Verify /dev/urandom root write forwards entropy and non-root write fails.
        assert_eq!(
            fs.open("urandom", O_WRONLY, Caller::new(42, 1000, 1000))
                .expect_err("non-root urandom write"),
            FsError::NotPermitted
        );
        let ur = fs.open("urandom", O_WRONLY, root).expect("root urandom");
        assert_eq!(fs.write(ur, 0, b"seed").expect("write entropy"), 4);
        assert_eq!(fs.backend.written_entropy, b"seed");
        fs.close(ur);

        let mut raw = [0u8; 48];
        assert_eq!(fs.read_with_flags(kbd, 0, &mut raw, 0).expect("read"), 48);
        let ev0 = evdev::InputEvent::from_bytes(raw[0..24].try_into().expect("ev0"));
        assert_eq!((ev0.type_, ev0.code, ev0.value), (evdev::EV_KEY, 30, 1));
        fs.close(ptr);
        fs.close(kbd);
    }
}
